// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! A minimal, panic-free, MSB-first bit reader for AV2 fixed-width `f(n)` syntax elements and direct bitstream descriptors.

use crate::error::{
    ByteAlignmentErrorKind, Error, Leb128ErrorKind, NsErrorKind, Result, RgErrorKind,
};
use crate::span::{BitOffset, ByteOffset};

#[expect(clippy::inline_always, reason = "measured symbol-decode hot path")]
#[inline(always)]
pub(crate) fn try_be_u64(data: &[u8], byte_index: usize) -> Option<u64> {
    let bytes = byte_index
        .checked_add(8)
        .and_then(|end| data.get(byte_index..end))?;
    let bytes = <[u8; 8]>::try_from(bytes).ok()?;
    Some(u64::from_be_bytes(bytes))
}

#[expect(clippy::inline_always, reason = "measured symbol-decode hot path")]
#[inline(always)]
pub(crate) fn be_window(data: &[u8], byte_index: usize) -> u64 {
    if let Some(window) = try_be_u64(data, byte_index) {
        return window;
    }
    let mut window = 0u64;
    let tail = data.get(byte_index..).unwrap_or_default();
    for (offset, &byte) in tail.iter().take(8).enumerate() {
        window |= u64::from(byte) << (56 - offset * 8);
    }
    window
}

/// Reads fixed-width bit fields MSB-first, matching the AV2 `f(n)` descriptor.
#[derive(Debug)]
pub struct BitReader<'a> {
    data: &'a [u8],
    base: ByteOffset,
    byte_pos: usize,
    bit_pos: u8,
}

impl<'a> BitReader<'a> {
    /// Creates a bit reader over `data`, whose first byte is at absolute `base`.
    #[must_use]
    pub const fn new(data: &'a [u8], base: ByteOffset) -> Self {
        Self {
            data,
            base,
            byte_pos: 0,
            bit_pos: 0,
        }
    }

    /// Returns the absolute byte offset of the next bit to be read.
    #[must_use]
    pub const fn byte_offset(&self) -> ByteOffset {
        self.base.saturating_add(self.byte_pos as u64)
    }

    /// Returns the bit position (`0..=7`, MSB-first) within the current byte.
    #[must_use]
    pub const fn bit_offset(&self) -> BitOffset {
        BitOffset::from_bits(self.bit_pos)
    }

    /// Returns the absolute bit offset (`byte_offset * 8 + bit_offset`).
    #[must_use]
    pub const fn abs_bit_offset(&self) -> u64 {
        self.byte_offset()
            .get()
            .saturating_mul(8)
            .saturating_add(self.bit_pos as u64)
    }

    /// Returns `true` if the reader is positioned on a byte boundary.
    #[must_use]
    pub const fn is_byte_aligned(&self) -> bool {
        self.bit_pos == 0
    }

    /// Returns the number of bits not yet read from this reader.
    #[must_use]
    pub fn remaining_bits(&self) -> u64 {
        let total_bits = self.data.len().saturating_mul(8);
        total_bits.saturating_sub(self.consumed_bit_count()) as u64
    }

    /// Returns the number of bits read so far from this reader (relative to its start).
    #[must_use]
    pub fn consumed_bits(&self) -> u64 {
        self.consumed_bit_count() as u64
    }

    const fn consumed_bit_count(&self) -> usize {
        self.byte_pos
            .saturating_mul(8)
            .saturating_add(self.bit_pos as usize)
    }

    /// Reads a single bit (MSB-first).
    ///
    /// # Errors
    /// Returns [`Error::UnexpectedEof`] at end of input.
    #[inline]
    pub fn read_bit(&mut self) -> Result<u8> {
        let Some(&byte) = self.data.get(self.byte_pos) else {
            return Err(Error::UnexpectedEof {
                offset: self.byte_offset(),
                needed: 1,
            });
        };
        let bit = (byte >> (7 - self.bit_pos)) & 1;
        self.bit_pos += 1;
        if self.bit_pos == 8 {
            self.bit_pos = 0;
            self.byte_pos += 1;
        }
        Ok(bit)
    }

    /// Reads a single bit as a boolean flag, matching the AV2 `f(1)` flag idiom.
    ///
    /// # Errors
    /// Returns [`Error::UnexpectedEof`] at end of input.
    #[inline]
    pub fn read_flag(&mut self) -> Result<bool> {
        Ok(self.read_bit()? != 0)
    }

    /// Reads `n` bits (MSB-first) into a `u32`.
    ///
    /// # Errors
    /// Returns [`Error::BitWidthTooLarge`] if `n > 32`, or [`Error::UnexpectedEof`] if fewer than `n` bits remain (the reader is then positioned at end of input, matching the per-bit consumption it replaces).
    #[inline]
    pub fn read_bits(&mut self, n: u32) -> Result<u32> {
        if n > 32 {
            return Err(Error::BitWidthTooLarge {
                requested: n,
                max: 32,
            });
        }
        if n == 0 {
            return Ok(0);
        }
        let bit_pos = u32::from(self.bit_pos);
        if let Some(window) = try_be_u64(self.data, self.byte_pos) {
            let total_bit = bit_pos + n;
            self.byte_pos += (total_bit / 8) as usize;
            self.bit_pos = (total_bit % 8) as u8;
            return Ok((window >> (64 - total_bit)) as u32 & (u32::MAX >> (32 - n)));
        }
        let window = be_window(self.data, self.byte_pos);
        self.advance_checked(n)?;
        Ok((window >> (64 - bit_pos - n)) as u32 & (u32::MAX >> (32 - n)))
    }

    fn advance_checked(&mut self, n: u32) -> Result<()> {
        let start = self.consumed_bit_count();
        let within_payload = start
            .checked_add(n as usize)
            .is_some_and(|end| end <= self.data.len().saturating_mul(8));
        if !within_payload {
            self.byte_pos = self.data.len();
            self.bit_pos = 0;
            return Err(Error::UnexpectedEof {
                offset: self.byte_offset(),
                needed: 1,
            });
        }
        let consumed = start + n as usize;
        self.byte_pos = consumed / 8;
        self.bit_pos = (consumed % 8) as u8;
        Ok(())
    }

    /// Reads `n` bits (MSB-first) into a `u8`.
    ///
    /// # Errors
    /// Returns [`Error::BitWidthTooLarge`] if `n > 8`, or [`Error::UnexpectedEof`] if fewer than `n` bits remain.
    #[inline]
    pub fn read_bits_u8(&mut self, n: u32) -> Result<u8> {
        if n > 8 {
            return Err(Error::BitWidthTooLarge {
                requested: n,
                max: 8,
            });
        }
        Ok(self.read_bits(n)? as u8)
    }

    /// Skips `n` bits, reading them in 32-bit chunks.
    ///
    /// # Errors
    /// Returns [`Error::UnexpectedEof`] at end of input, with the reader positioned at end of input.
    pub fn skip_bits(&mut self, mut n: u64) -> Result<()> {
        while n > 0 {
            let chunk = n.min(32) as u32;
            self.read_bits(chunk)?;
            n -= u64::from(chunk);
        }
        Ok(())
    }

    /// Reads an AV2 `su(n)` signed integer descriptor (AV2 v1.0.0 § 4.11.7).
    ///
    /// # Errors
    /// Returns [`Error::BitWidthTooLarge`] if `n == 0` or `n > 32`, or [`Error::UnexpectedEof`] if fewer than `n` bits remain.
    #[inline]
    pub fn read_su(&mut self, n: u32) -> Result<i32> {
        if n == 0 || n > 32 {
            return Err(Error::BitWidthTooLarge {
                requested: n,
                max: 32,
            });
        }
        let value = self.read_bits(n)?;
        let shift = 32 - n;
        Ok(((value << shift) as i32) >> shift)
    }

    /// Reads an AV2 `uvlc()` descriptor (AV2 v1.0.0 § 4.11.3).
    ///
    /// # Errors
    /// Returns [`Error::UnexpectedEof`] if the code is truncated, or [`Error::InvalidUvlc`] if the code has 32 or more leading zero bits.
    pub fn read_uvlc(&mut self) -> Result<u32> {
        if let Some(window) = try_be_u64(self.data, self.byte_pos) {
            let bit_pos = u32::from(self.bit_pos);
            let shifted = window << bit_pos;
            let lz = shifted.leading_zeros();
            let total_bits = 2 * lz + 1;
            if lz < 32 && bit_pos + total_bits <= 64 {
                let suffix = if lz == 0 {
                    0
                } else {
                    ((shifted << (lz + 1)) >> (64 - lz)) as u32
                };
                let advance = bit_pos + total_bits;
                self.byte_pos += (advance / 8) as usize;
                self.bit_pos = (advance % 8) as u8;
                return Ok(suffix + (1u32 << lz) - 1);
            }
        }
        let mut leading_zeros = 0u32;
        loop {
            let offset = self.byte_offset();
            let bit_offset = self.bit_offset();
            let done = self.read_bit()?;
            if done == 1 {
                break;
            }
            leading_zeros += 1;
            if leading_zeros >= 32 {
                return Err(Error::InvalidUvlc { offset, bit_offset });
            }
        }
        let suffix = self.read_bits(leading_zeros)?;
        Ok(suffix + (1u32 << leading_zeros) - 1)
    }

    /// Reads an AV2 `svlc()` signed variable-length descriptor (AV2 v1.0.0 § 4.11.4).
    ///
    /// # Errors
    /// Propagates [`Error::UnexpectedEof`] or [`Error::InvalidUvlc`] from [`Self::read_uvlc`] (the only failure paths; `svlc()` reads no further bits).
    pub fn read_svlc(&mut self) -> Result<i32> {
        let value = self.read_uvlc()?;
        let half = ((value + 1) >> 1) as i32;
        if value & 1 == 1 { Ok(half) } else { Ok(-half) }
    }

    /// Reads an AV2 `leb128()` descriptor (AV2 v1.0.0 § 4.11.6).
    ///
    /// # Errors
    /// Returns [`Error::UnexpectedEof`] if the code is truncated, or [`Error::InvalidLeb128`] if it uses more than eight bytes or the decoded value exceeds `(1 << 32) - 1`.
    pub fn read_leb128(&mut self) -> Result<u32> {
        let start_offset = self.byte_offset();
        let mut value: u64 = 0;
        for i in 0..8u32 {
            let byte = self.read_bits_u8(8)?;
            value |= u64::from(byte & 0x7f) << (i * 7);
            if byte & 0x80 == 0 {
                return u32::try_from(value).map_err(|_| Error::InvalidLeb128 {
                    offset: start_offset,
                    kind: Leb128ErrorKind::ValueOverflow,
                });
            }
        }
        Err(Error::InvalidLeb128 {
            offset: start_offset,
            kind: Leb128ErrorKind::TooManyBytes,
        })
    }

    /// Reads an AV2 `ns(n)` non-symmetric integer descriptor (AV2 v1.0.0 § 4.11.8).
    ///
    /// # Errors
    /// Returns [`Error::InvalidNs`] if `n == 0`, or [`Error::UnexpectedEof`] if the encoded value is truncated.
    pub fn read_ns(&mut self, n: u32) -> Result<u32> {
        if n == 0 {
            return Err(Error::InvalidNs {
                offset: self.byte_offset(),
                bit_offset: self.bit_offset(),
                kind: NsErrorKind::ZeroDomain,
            });
        }
        let w = u32::BITS - n.leading_zeros();
        let m = if w == u32::BITS {
            u32::MAX - n + 1
        } else {
            (1u32 << w) - n
        };
        let v = self.read_bits(w - 1)?;
        let value = if v < m {
            v
        } else {
            let extra_bit = u32::from(self.read_bit()?);
            (v << 1) - m + extra_bit
        };
        Ok(value)
    }

    /// Reads an AV2 `rg(n)` Rice-Golomb descriptor (AV2 v1.0.0 § 4.11.10).
    ///
    /// # Errors
    /// Returns [`Error::BitWidthTooLarge`] if `n > 32`, [`Error::InvalidRg`] if the unary prefix does not terminate within 32 bits or the value does not fit in a `u32`, or [`Error::UnexpectedEof`] if the code is truncated.
    pub fn read_rg(&mut self, n: u32) -> Result<u32> {
        if n > 32 {
            return Err(Error::BitWidthTooLarge {
                requested: n,
                max: 32,
            });
        }
        if let Some(window) = try_be_u64(self.data, self.byte_pos) {
            let bit_pos = u32::from(self.bit_pos);
            let shifted = window << bit_pos;
            let q = (!shifted).leading_zeros();
            let total_bits = q + 1 + n;
            if q < 32 && bit_pos + total_bits <= 64 {
                let remainder = if n == 0 {
                    0
                } else {
                    ((shifted << (q + 1)) >> (64 - n)) as u32
                };
                let base = if q == 0 {
                    Some(0u32)
                } else if n == u32::BITS {
                    None
                } else {
                    q.checked_mul(1u32 << n)
                };
                if let Some(value) = base.and_then(|b| b.checked_add(remainder)) {
                    let advance = bit_pos + total_bits;
                    self.byte_pos += (advance / 8) as usize;
                    self.bit_pos = (advance % 8) as u8;
                    return Ok(value);
                }
            }
        }
        let start_offset = self.byte_offset();
        let start_bit_offset = self.bit_offset();
        for q in 0u32..32 {
            if self.read_bit()? == 0 {
                let remainder = self.read_bits(n)?;
                let overflow = || Error::InvalidRg {
                    offset: start_offset,
                    bit_offset: start_bit_offset,
                    kind: RgErrorKind::ValueOverflow,
                };
                let base = if q == 0 {
                    0
                } else if n == u32::BITS {
                    return Err(overflow());
                } else {
                    q.checked_mul(1u32 << n).ok_or_else(overflow)?
                };
                return base.checked_add(remainder).ok_or_else(overflow);
            }
        }
        Err(Error::InvalidRg {
            offset: start_offset,
            bit_offset: start_bit_offset,
            kind: RgErrorKind::PrefixTooLong,
        })
    }

    /// Splits off a sub-reader over the next `n` bytes and advances this reader past them.
    ///
    /// # Errors
    /// Returns [`Error::UnexpectedEof`] if fewer than `n` bytes remain.
    pub fn take_bytes(&mut self, n: usize) -> Result<BitReader<'a>> {
        debug_assert_eq!(
            self.bit_pos, 0,
            "take_bytes requires the reader to be byte-aligned"
        );
        let slice = self
            .byte_pos
            .checked_add(n)
            .and_then(|end| self.data.get(self.byte_pos..end));
        let Some(slice) = slice else {
            let available = self.data.len().saturating_sub(self.byte_pos);
            return Err(Error::UnexpectedEof {
                offset: self.byte_offset(),
                needed: n.saturating_sub(available),
            });
        };
        let base = self.byte_offset();
        self.byte_pos = self.byte_pos.saturating_add(n);
        Ok(BitReader::new(slice, base))
    }
    pub(crate) fn read_raw_bytes(
        &mut self,
        n: usize,
        mut consume: impl FnMut(usize, u8),
    ) -> Result<()> {
        if self.is_byte_aligned()
            && let Ok(bytes) = self.take_bytes(n)
        {
            for (index, &byte) in bytes.data.iter().enumerate() {
                consume(index, byte);
            }
        } else {
            for index in 0..n {
                consume(index, self.read_bits_u8(8)?);
            }
        }
        Ok(())
    }

    /// Parses AV2 `byte_alignment()` and validates all alignment bits are zero (AV2 v1.0.0 § 5.2.4 / § 6.2.4).
    ///
    /// # Errors
    /// Returns [`Error::InvalidByteAlignment`] if an alignment bit is non-zero, or [`Error::UnexpectedEof`] if the reader cannot reach a byte boundary.
    pub fn byte_align_zero(&mut self) -> Result<()> {
        if self.bit_pos == 0 {
            return Ok(());
        }
        if let Some(&byte) = self.data.get(self.byte_pos)
            && (byte & ((1u8 << (8 - self.bit_pos)) - 1)) == 0
        {
            self.byte_pos += 1;
            self.bit_pos = 0;
            return Ok(());
        }
        while !self.is_byte_aligned() {
            let offset = self.byte_offset();
            let bit_offset = self.bit_offset();
            if self.read_flag()? {
                return Err(Error::InvalidByteAlignment {
                    offset,
                    bit_offset,
                    kind: ByteAlignmentErrorKind::ZeroBitNotZero,
                });
            }
        }
        Ok(())
    }
    pub(crate) fn try_consume_valid_trailing_bits(&mut self, nb_bits: u64) -> bool {
        if nb_bits == 0 || nb_bits != self.remaining_bits() {
            return false;
        }
        let Some(&first_byte) = self.data.get(self.byte_pos) else {
            return false;
        };
        let mask = 0xFFu8 >> self.bit_pos;
        let expected = 1u8 << (7 - self.bit_pos);
        if (first_byte & mask) != expected {
            return false;
        }
        if self.data[self.byte_pos + 1..].iter().any(|&b| b != 0) {
            return false;
        }
        self.byte_pos = self.data.len();
        self.bit_pos = 0;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_bits::{Bits, reader_at_zero};

    #[test]
    fn bit_flag_offset_raw_and_width_checks() {
        let mut r = reader_at_zero(&[0b1011_0010]);
        assert_eq!(
            (
                r.read_bit().unwrap(),
                r.read_bits(3).unwrap(),
                r.read_bits(4).unwrap()
            ),
            (1, 0b011, 0b0010)
        );
        assert!(matches!(r.read_bit(), Err(Error::UnexpectedEof { .. })));

        let mut rf = reader_at_zero(&[0b1000_0000]);
        assert!(rf.read_flag().unwrap());
        for _ in 0..7 {
            assert!(!rf.read_flag().unwrap());
        }
        assert!(matches!(rf.read_flag(), Err(Error::UnexpectedEof { .. })));

        let mut ro = BitReader::new(&[0xFF, 0x00], ByteOffset::new(10));
        assert_eq!(
            (ro.byte_offset(), ro.is_byte_aligned(), ro.remaining_bits()),
            (ByteOffset::new(10), true, 16)
        );
        let _ = ro.read_bits(8).unwrap();
        assert_eq!(
            (ro.byte_offset(), ro.is_byte_aligned()),
            (ByteOffset::new(11), true)
        );
        let _ = ro.read_bit().unwrap();
        assert_eq!(
            (
                ro.bit_offset().get(),
                ro.is_byte_aligned(),
                ro.remaining_bits()
            ),
            (1, false, 7)
        );

        let mut rc = reader_at_zero(&[0b1011_0010, 0b0111_0101, 0b1100_1110, 0b0001_1011]);
        assert_eq!(
            (
                rc.read_bits(3).unwrap(),
                rc.read_bits(13).unwrap(),
                rc.read_bits(16).unwrap()
            ),
            (0b101, 0b1_0010_0111_0101, 0b1100_1110_0001_1011)
        );
        assert!(matches!(rc.read_bits(1), Err(Error::UnexpectedEof { .. })));

        let mut raw = reader_at_zero(&[0xF1, 0x23, 0x45]);
        assert_eq!(raw.read_bits_u8(4).unwrap(), 0xF);
        let mut field = [0; 2];
        raw.read_raw_bytes(2, |i, b| field[i] = b).unwrap();
        assert_eq!((field, raw.read_bits_u8(4).unwrap()), ([0x12, 0x34], 5));

        let mut eof = BitReader::new(&[0xAB], ByteOffset::new(4));
        let _ = eof.read_bits(6).unwrap();
        assert!(
            matches!(eof.read_bits(5), Err(Error::UnexpectedEof { offset, needed: 1 }) if offset == ByteOffset::new(5))
        );
        assert!(eof.remaining_bits() == 0 && eof.is_byte_aligned());

        let mut wide = reader_at_zero(&[0xFF; 5]);
        assert!(matches!(
            wide.read_bits(33),
            Err(Error::BitWidthTooLarge {
                requested: 33,
                max: 32
            })
        ));
        assert!(matches!(
            wide.read_bits_u8(9),
            Err(Error::BitWidthTooLarge {
                requested: 9,
                max: 8
            })
        ));
        assert_eq!(wide.byte_offset(), ByteOffset::new(0));

        let mut sub_parent = BitReader::new(&[0x11, 0x22, 0x33, 0x44], ByteOffset::new(10));
        let mut sub = sub_parent.take_bytes(2).unwrap();
        assert_eq!(
            (
                sub_parent.byte_offset(),
                sub.byte_offset(),
                sub.read_bits_u8(8).unwrap(),
                sub.read_bits_u8(8).unwrap()
            ),
            (ByteOffset::new(12), ByteOffset::new(10), 0x11, 0x22)
        );
        assert!(matches!(
            sub.read_bits_u8(8),
            Err(Error::UnexpectedEof { .. })
        ));
        assert_eq!(sub_parent.read_bits_u8(8).unwrap(), 0x33);

        let mut zparent = reader_at_zero(&[0xAB]);
        let mut zsub = zparent.take_bytes(0).unwrap();
        assert!(
            zsub.remaining_bits() == 0
                && matches!(zsub.read_bit(), Err(Error::UnexpectedEof { .. }))
        );
        assert_eq!(zparent.read_bits_u8(8).unwrap(), 0xAB);

        let mut short = reader_at_zero(&[0x01, 0x02]);
        assert!(
            matches!(short.take_bytes(3), Err(Error::UnexpectedEof { .. }))
                && short.byte_offset() == ByteOffset::new(0)
        );

        let mut ok_align = reader_at_zero(&[0b1000_0000]);
        ok_align.read_bit().unwrap();
        ok_align.byte_align_zero().unwrap();
        assert!(ok_align.is_byte_aligned());
        let mut bad_align = reader_at_zero(&[0b1100_0000]);
        bad_align.read_bit().unwrap();
        assert!(matches!(
            bad_align.byte_align_zero(),
            Err(Error::InvalidByteAlignment { .. })
        ));
    }

    #[test]
    fn descriptor_uvlc_svlc_leb128_ns_rg_su_vectors() {
        for (b, exp) in [(0b1000_0000, 0), (0b0100_0000, 1), (0b0110_0000, 2)] {
            assert_eq!(reader_at_zero(&[b]).read_uvlc().unwrap(), exp);
        }
        assert!(matches!(
            reader_at_zero(&[]).read_uvlc(),
            Err(Error::UnexpectedEof { .. })
        ));
        assert!(matches!(
            reader_at_zero(&[0x00]).read_uvlc(),
            Err(Error::UnexpectedEof { .. })
        ));
        assert!(matches!(
            reader_at_zero(&[0; 4]).read_uvlc(),
            Err(Error::InvalidUvlc { .. })
        ));

        for (b, exp) in [
            (0b1000_0000, 0),
            (0b0100_0000, 1),
            (0b0110_0000, -1),
            (0b0010_0000, 2),
            (0b0010_1000, -2),
        ] {
            assert_eq!(reader_at_zero(&[b]).read_svlc().unwrap(), exp);
        }
        assert!(matches!(
            reader_at_zero(&[]).read_svlc(),
            Err(Error::UnexpectedEof { .. })
        ));
        assert!(matches!(
            reader_at_zero(&[0; 4]).read_svlc(),
            Err(Error::InvalidUvlc { .. })
        ));

        for (bytes, exp, off) in [
            (&[0x00u8][..], 0, 1),
            (&[0x7F][..], 127, 1),
            (&[0x80, 0x01][..], 128, 2),
            (&[0xE5, 0x8E, 0x26][..], 624_485, 3),
        ] {
            let mut r = reader_at_zero(bytes);
            assert_eq!(
                (r.read_leb128().unwrap(), r.byte_offset().get()),
                (exp, off)
            );
        }
        assert!(matches!(
            reader_at_zero(&[0x80]).read_leb128(),
            Err(Error::UnexpectedEof { .. })
        ));
        assert!(matches!(
            reader_at_zero(&[0x80; 9]).read_leb128(),
            Err(Error::InvalidLeb128 { .. })
        ));
        assert!(matches!(
            reader_at_zero(&[0xFF, 0xFF, 0xFF, 0xFF, 0x7F]).read_leb128(),
            Err(Error::InvalidLeb128 { .. })
        ));

        let mut ns8 = reader_at_zero(&[0b1010_0000]);
        assert_eq!((ns8.read_ns(8).unwrap(), ns8.bit_offset().get()), (5, 3));
        for (b, exp) in [(0x00, 0), (0x40, 1), (0x80, 2), (0xC0, 3), (0xE0, 4)] {
            assert_eq!(reader_at_zero(&[b]).read_ns(5).unwrap(), exp);
        }
        let mut ns1 = reader_at_zero(&[0xFF]);
        assert_eq!((ns1.read_ns(1).unwrap(), ns1.bit_offset().get()), (0, 0));
        assert!(
            matches!(ns1.read_ns(0), Err(Error::InvalidNs { .. })) && ns1.bit_offset().get() == 0
        );

        for (bytes, exp) in [
            (&[0b0100_0000u8][..], 2),
            (&[0b1011_0000][..], 7),
            (&[0][..], 0),
            (&[0xFF, 0xFF, 0xFF, 0xFE, 0xC0][..], 127),
        ] {
            assert_eq!(reader_at_zero(bytes).read_rg(2).unwrap(), exp);
        }
        assert!(matches!(
            reader_at_zero(&[0xFF; 4]).read_rg(2),
            Err(Error::InvalidRg { .. })
        ));
        assert!(matches!(
            reader_at_zero(&[]).read_rg(2),
            Err(Error::UnexpectedEof { .. })
        ));
        assert!(matches!(
            reader_at_zero(&[0]).read_rg(33),
            Err(Error::BitWidthTooLarge {
                requested: 33,
                max: 32
            })
        ));

        for (bytes, w, exp) in [
            (&[0x00u8][..], 1, 0),
            (&[0x80][..], 1, -1),
            (&[0x50][..], 4, 5),
            (&[0xB0][..], 4, -5),
            (&[0x80, 0x00][..], 10, -512),
            (&[0x7F, 0xC0][..], 10, 511),
            (&[0x80, 0, 0, 0][..], 32, i32::MIN),
            (&[0x7F, 0xFF, 0xFF, 0xFF][..], 32, i32::MAX),
            (&[0xFF; 4][..], 32, -1),
        ] {
            assert_eq!(reader_at_zero(bytes).read_su(w).unwrap(), exp);
        }
        assert!(matches!(
            reader_at_zero(&[]).read_su(4),
            Err(Error::UnexpectedEof { .. })
        ));
        for w in [0, 33] {
            let mut r = reader_at_zero(&[0xFF; 5]);
            assert!(
                matches!(r.read_su(w), Err(Error::BitWidthTooLarge { .. }))
                    && r.byte_offset() == ByteOffset::new(0)
            );
        }
    }

    #[test]
    fn windowed_uvlc_and_rg_match_per_bit_across_alignments() {
        fn ref_uvlc(r: &mut BitReader<'_>) -> Result<u32> {
            let mut lz = 0u32;
            loop {
                let (offset, bit_offset) = (r.byte_offset(), r.bit_offset());
                if r.read_bit()? == 1 {
                    break;
                }
                lz += 1;
                if lz >= 32 {
                    return Err(Error::InvalidUvlc { offset, bit_offset });
                }
            }
            Ok(r.read_bits(lz)? + (1u32 << lz) - 1)
        }
        fn ref_rg(r: &mut BitReader<'_>, n: u32) -> Result<u32> {
            let (offset, bit_offset) = (r.byte_offset(), r.bit_offset());
            for q in 0u32..32 {
                if r.read_bit()? == 0 {
                    let rem = r.read_bits(n)?;
                    let ov = || Error::InvalidRg {
                        offset,
                        bit_offset,
                        kind: RgErrorKind::ValueOverflow,
                    };
                    let base = if q == 0 {
                        0
                    } else if n == 32 {
                        return Err(ov());
                    } else {
                        q.checked_mul(1u32 << n).ok_or_else(ov)?
                    };
                    return base.checked_add(rem).ok_or_else(ov);
                }
            }
            Err(Error::InvalidRg {
                offset,
                bit_offset,
                kind: RgErrorKind::PrefixTooLong,
            })
        }
        for &(lz, suffix) in &[
            (0, 0),
            (1, 0),
            (1, 1),
            (15, 0x5555),
            (30, 0x2AAA_AAAA),
            (31, 0x7FFF_FFFF),
            (32, 0),
        ] {
            for offset in 0..8u32 {
                let mut b = Bits::default();
                for _ in 0..offset {
                    b.bit(1);
                }
                for _ in 0..lz {
                    b.bit(0);
                }
                if lz < 32 {
                    b.bit(1);
                    b.f(suffix, lz);
                }
                let mut data = b.into_bytes();
                data.resize(data.len().max(16), 0);
                let (mut a, mut e) = (reader_at_zero(&data), reader_at_zero(&data));
                let _ = (a.read_bits(offset).unwrap(), e.read_bits(offset).unwrap());
                assert_eq!(
                    a.read_uvlc().map_err(|x| format!("{x:?}")),
                    ref_uvlc(&mut e).map_err(|x| format!("{x:?}"))
                );
                assert_eq!(a.consumed_bits(), e.consumed_bits());
            }
        }
        for &(n, q, rem) in &[
            (0, 0, 0),
            (0, 31, 0),
            (5, 12, 21),
            (31, 1, 0x7FFF_FFFF),
            (31, 2, 0),
            (32, 0, u32::MAX),
            (32, 1, 0),
            (2, 32, 0),
        ] {
            for offset in 0..8u32 {
                let mut b = Bits::default();
                for _ in 0..offset {
                    b.bit(0);
                }
                for _ in 0..q {
                    b.bit(1);
                }
                if q < 32 {
                    b.bit(0);
                    b.f(rem, n);
                }
                let mut data = b.into_bytes();
                data.resize(data.len().max(16), 0);
                let (mut a, mut e) = (reader_at_zero(&data), reader_at_zero(&data));
                let _ = (a.read_bits(offset).unwrap(), e.read_bits(offset).unwrap());
                assert_eq!(
                    a.read_rg(n).map_err(|x| format!("{x:?}")),
                    ref_rg(&mut e, n).map_err(|x| format!("{x:?}"))
                );
                assert_eq!(a.consumed_bits(), e.consumed_bits());
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use crate::test_bits::reader_at_zero;
    use proptest::prelude::*;
    proptest! {
        #[test]
        fn read_bits_matches_per_bit_reference(
            data in proptest::collection::vec(any::<u8>(), 0..12),
            widths in proptest::collection::vec(0u32..=32, 1..8),
        ) {
            let (mut chunked, mut reference) = (reader_at_zero(&data), reader_at_zero(&data));
            for n in widths {
                let expected = (0..n).try_fold(0u32, |acc, _| Ok::<_, Error>((acc << 1) | u32::from(reference.read_bit()?)));
                match (expected, chunked.read_bits(n)) {
                    (Ok(e), Ok(a)) => prop_assert_eq!(e, a),
                    (Err(_), Err(_)) => {}
                    (e, a) => return Err(TestCaseError::fail(format!("mismatch: {e:?} vs {a:?}"))),
                }
                prop_assert_eq!(reference.consumed_bits(), chunked.consumed_bits());
            }
        }
        #[test]
        fn descriptor_readers_never_panic(
            data in proptest::collection::vec(any::<u8>(), 0..64),
            n in 0u32..=64,
        ) {
            let _ = reader_at_zero(&data).read_uvlc();
            let _ = reader_at_zero(&data).read_svlc();
            let _ = reader_at_zero(&data).read_leb128();
            let _ = reader_at_zero(&data).read_ns(n);
            let _ = reader_at_zero(&data).read_rg(n.min(32));
            let _ = reader_at_zero(&data).read_su(n.min(32));
            let mut align = reader_at_zero(&data);
            let _ = align.read_bits(n.min(7));
            let _ = align.byte_align_zero();
        }
    }
}
