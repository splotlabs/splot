// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! A minimal, panic-free, MSB-first bit writer that is the exact inverse of [`crate::bitio::BitReader`] (`ENC-BITSTREAM-WRITER`).

use crate::write::error::{WriteError, WriteResult};

/// Writes fixed-width bit fields MSB-first, the inverse of [`crate::bitio::BitReader`].
#[derive(Debug, Default, Clone)]
pub struct BitWriter {
    /// Completed bytes, in emission order.
    bytes: Vec<u8>,
    /// Bits accumulated into the in-progress byte, packed toward the LSB; the most significant of the `nbits` low bits is the first bit written.
    current: u8,
    /// Number of bits held in `current` (`0..=7`); `0` means no partial byte.
    nbits: u8,
}

impl BitWriter {
    /// Creates an empty bit writer.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            bytes: Vec::new(),
            current: 0,
            nbits: 0,
        }
    }

    /// Creates an empty bit writer with room for at least `bytes` completed bytes.
    #[must_use]
    pub fn with_capacity(bytes: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(bytes),
            current: 0,
            nbits: 0,
        }
    }

    /// Returns `true` if the writer is positioned on a byte boundary.
    #[must_use]
    pub const fn is_byte_aligned(&self) -> bool {
        self.nbits == 0
    }

    /// Returns the number of bits written so far.
    #[must_use]
    pub fn bit_len(&self) -> u64 {
        (self.bytes.len() as u64)
            .saturating_mul(8)
            .saturating_add(u64::from(self.nbits))
    }

    /// Writes a single bit (MSB-first).
    ///
    /// # Errors
    /// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
    #[inline]
    pub fn write_bit(&mut self, bit: u8) -> WriteResult<()> {
        if bit > 1 {
            return Err(WriteError::ValueTooWide {
                value: u64::from(bit),
                width_bits: 1,
            });
        }
        self.current = (self.current << 1) | bit;
        self.nbits += 1;
        if self.nbits == 8 {
            self.bytes.push(self.current);
            self.current = 0;
            self.nbits = 0;
        }
        Ok(())
    }

    /// Writes a boolean flag as a single bit, the inverse of [`crate::bitio::BitReader::read_flag`] and the boolean spelling of [`BitWriter::write_bit`] for the AV2 `f(1)` flag idiom.
    ///
    /// # Errors
    /// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
    #[inline]
    pub fn write_flag(&mut self, flag: bool) -> WriteResult<()> {
        self.write_bit(u8::from(flag))
    }

    /// Writes the low `n` bits of `value` (MSB-first), the inverse of [`crate::bitio::BitReader::read_bits`].
    ///
    /// # Errors
    /// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
    #[inline]
    pub fn write_bits(&mut self, value: u32, n: u32) -> WriteResult<()> {
        if n > 32 {
            return Err(WriteError::BitWidthTooLarge {
                requested: n,
                max: 32,
            });
        }
        if n < 32 && value >= (1u32 << n) {
            return Err(WriteError::ValueTooWide {
                value: u64::from(value),
                width_bits: n,
            });
        }
        if n == 0 {
            return Ok(());
        }
        let acc = (u64::from(self.current) << n) | u64::from(value);
        let mut total = u32::from(self.nbits) + n;
        while total >= 8 {
            total -= 8;
            self.bytes.push((acc >> total) as u8);
        }
        self.nbits = total as u8;
        self.current = (acc & ((1u64 << total) - 1)) as u8;
        Ok(())
    }

    /// Writes the low `n` bits of a `u8` value (MSB-first), the inverse of [`crate::bitio::BitReader::read_bits_u8`].
    ///
    /// # Errors
    /// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
    #[inline]
    pub fn write_bits_u8(&mut self, value: u8, n: u32) -> WriteResult<()> {
        if n > 8 {
            return Err(WriteError::BitWidthTooLarge {
                requested: n,
                max: 8,
            });
        }
        self.write_bits(u32::from(value), n)
    }

    /// Writes an AV2 `su(n)` signed integer descriptor (AV2 v1.0.0 § 4.11.7, `docs/spec/av2/1.0.0/04-conventions.md#s-4-11-7`), the inverse of [`crate::bitio::BitReader::read_su`].
    ///
    /// # Errors
    /// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
    pub fn write_su(&mut self, value: i32, n: u32) -> WriteResult<()> {
        if n == 0 || n > 32 {
            return Err(WriteError::BitWidthTooLarge {
                requested: n,
                max: 32,
            });
        }
        let sign_mask = 1i64 << (n - 1);
        let lo = -sign_mask;
        let hi = sign_mask - 1;
        let value = i64::from(value);
        if value < lo || value > hi {
            return Err(WriteError::ValueOutOfRange {
                descriptor: "su",
                value,
            });
        }
        let field_mask: i64 = if n == 32 {
            i64::from(u32::MAX)
        } else {
            (1i64 << n) - 1
        };
        let coded = (value & field_mask) as u32;
        self.write_bits(coded, n)
    }

    /// Writes an AV2 `uvlc()` descriptor (AV2 v1.0.0 § 4.11.3, `docs/spec/av2/1.0.0/04-conventions.md#s-4-11-3`), the inverse of [`crate::bitio::BitReader::read_uvlc`].
    ///
    /// # Errors
    /// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
    pub fn write_uvlc(&mut self, value: u32) -> WriteResult<()> {
        let m = u64::from(value) + 1;
        if m > u64::from(u32::MAX) {
            return Err(WriteError::ValueOutOfRange {
                descriptor: "uvlc",
                value: i64::from(value),
            });
        }
        let m = m as u32;
        let leading_zeros = m.ilog2();
        if leading_zeros == 0 {
            self.write_bit(1)
        } else if leading_zeros <= 15 {
            self.write_bits(m, 2 * leading_zeros + 1)
        } else {
            self.write_bits(0, leading_zeros)?;
            self.write_bits(m, leading_zeros + 1)
        }
    }

    /// Writes an AV2 `svlc()` signed variable-length descriptor (AV2 v1.0.0 § 4.11.4, `docs/spec/av2/1.0.0/04-conventions.md#s-4-11-4`), the inverse of [`crate::bitio::BitReader::read_svlc`].
    ///
    /// # Errors
    /// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
    pub fn write_svlc(&mut self, value: i32) -> WriteResult<()> {
        let v = if value > 0 {
            2 * i64::from(value) - 1
        } else {
            -2 * i64::from(value)
        };
        if v < 0 || v > i64::from(u32::MAX) - 1 {
            return Err(WriteError::ValueOutOfRange {
                descriptor: "svlc",
                value: i64::from(value),
            });
        }
        self.write_uvlc(v as u32)
    }

    /// Writes raw little-endian bytes for an AV2 `le(n)` descriptor (AV2 v1.0.0 § 4.11.5, `docs/spec/av2/1.0.0/04-conventions.md#s-4-11-5`).
    ///
    /// # Errors
    /// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
    pub fn write_le(&mut self, bytes: &[u8]) -> WriteResult<()> {
        if self.is_byte_aligned() {
            self.bytes.extend_from_slice(bytes);
            return Ok(());
        }
        for &byte in bytes {
            self.write_bits_u8(byte, 8)?;
        }
        Ok(())
    }

    /// Writes an AV2 `le(n)` descriptor from a `u64` (AV2 v1.0.0 § 4.11.5, `docs/spec/av2/1.0.0/04-conventions.md#s-4-11-5`).
    ///
    /// # Errors
    /// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
    pub fn write_le_u64(&mut self, value: u64, n: u32) -> WriteResult<()> {
        if n > 8 {
            return Err(WriteError::ByteWidthTooLarge {
                requested: n,
                max: 8,
            });
        }
        if n < 8 {
            let width_bits = 8 * n;
            if value >= (1u64 << width_bits) {
                return Err(WriteError::ValueTooWide { value, width_bits });
            }
        }
        self.write_le(&value.to_le_bytes()[..n as usize])
    }

    /// Writes an AV2 `leb128()` descriptor (AV2 v1.0.0 § 4.11.6, `docs/spec/av2/1.0.0/04-conventions.md#s-4-11-6`) in its canonical minimal-length form, the inverse of [`crate::bitio::BitReader::read_leb128`].
    ///
    /// # Errors
    /// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
    pub fn write_leb128(&mut self, mut remaining: u32) -> WriteResult<()> {
        let mut buf = [0u8; 5];
        let mut len = 0;
        loop {
            let mut byte = (remaining & 0x7f) as u8;
            remaining >>= 7;
            if remaining != 0 {
                byte |= 0x80;
            }
            buf[len] = byte;
            len += 1;
            if remaining == 0 {
                return self.write_le(&buf[..len]);
            }
        }
    }

    /// Writes an AV2 `ns(n)` non-symmetric integer descriptor (AV2 v1.0.0 § 4.11.8, `docs/spec/av2/1.0.0/04-conventions.md#s-4-11-8`), the inverse of [`crate::bitio::BitReader::read_ns`].
    ///
    /// # Errors
    /// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
    #[expect(clippy::many_single_char_names)]
    pub fn write_ns(&mut self, value: u32, n: u32) -> WriteResult<()> {
        if n == 0 {
            return Err(WriteError::ZeroWidth { descriptor: "ns" });
        }
        if value >= n {
            return Err(WriteError::ValueOutOfRange {
                descriptor: "ns",
                value: i64::from(value),
            });
        }
        let w = u32::BITS - n.leading_zeros();
        let m = (1u64 << w) - u64::from(n);
        let value = u64::from(value);
        if value < m {
            self.write_bits(value as u32, w - 1)
        } else {
            let t = value + m;
            let v = (t >> 1) as u32;
            let extra = (t & 1) as u8;
            self.write_bits(v, w - 1)?;
            self.write_bit(extra)
        }
    }

    /// Writes an AV2 `tu(mx)` truncated-unary descriptor (AV2 v1.0.0 § 4.11.9, `docs/spec/av2/1.0.0/04-conventions.md#s-4-11-9`), the inverse of the `read_tu` reader helper: `value` `1`-bits followed by a terminating `0`-bit, except that the final `0` is omitted when `value == mx` (the all-ones form, the descriptor's maximum).
    ///
    /// # Errors
    /// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
    pub fn write_tu(&mut self, value: u32, mx: u32) -> WriteResult<()> {
        if value > mx {
            return Err(WriteError::ValueOutOfRange {
                descriptor: "tu",
                value: i64::from(value),
            });
        }
        let mut rem = value;
        while rem >= 32 {
            self.write_bits(u32::MAX, 32)?;
            rem -= 32;
        }
        if value < mx {
            let pattern = (((1u64 << rem) - 1) << 1) as u32;
            self.write_bits(pattern, rem + 1)
        } else if rem > 0 {
            self.write_bits(((1u64 << rem) - 1) as u32, rem)
        } else {
            Ok(())
        }
    }

    /// Writes an AV2 `rg(n)` Rice-Golomb descriptor (AV2 v1.0.0 § 4.11.10, `docs/spec/av2/1.0.0/04-conventions.md#s-4-11-10`), the inverse of [`crate::bitio::BitReader::read_rg`]: a unary quotient prefix of `value >> n` one bits, a terminating zero bit, then an `n`-bit remainder.
    ///
    /// # Errors
    /// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
    pub fn write_rg(&mut self, value: u32, n: u32) -> WriteResult<()> {
        if n > 32 {
            return Err(WriteError::BitWidthTooLarge {
                requested: n,
                max: 32,
            });
        }
        let (quotient, remainder) = if n == 32 {
            (0u32, value)
        } else {
            (value >> n, value & ((1u32 << n) - 1))
        };
        if quotient >= 32 {
            return Err(WriteError::ValueOutOfRange {
                descriptor: "rg",
                value: i64::from(value),
            });
        }
        let prefix = (((1u64 << quotient) - 1) << 1) as u32;
        self.write_bits(prefix, quotient + 1)?;
        self.write_bits(remainder, n)
    }

    /// Pads the in-progress byte to the next byte boundary with zero bits, the inverse of [`crate::bitio::BitReader::byte_align_zero`] (AV2 v1.0.0 § 5.2.4 / § 6.2.4, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-2-4`). This is `byte_alignment()`, not `trailing_bits()` (§ 5.2.3) — see the type-level docs. A no-op when already byte-aligned.
    pub fn align_to_byte(&mut self) {
        if self.nbits != 0 {
            let pad = 8 - u32::from(self.nbits);
            self.bytes.push(self.current << pad);
            self.current = 0;
            self.nbits = 0;
        }
    }
    #[doc(hidden)]
    pub fn write_zero_bits(&mut self, mut n: u64) {
        if self.nbits != 0 {
            let pad = u64::from(8 - self.nbits);
            if n < pad {
                self.current <<= n as u32;
                self.nbits += n as u8;
                return;
            }
            self.align_to_byte();
            n -= pad;
        }
        let full_bytes = (n / 8) as usize;
        if full_bytes != 0 {
            self.bytes.resize(self.bytes.len() + full_bytes, 0);
        }
        let rem = (n % 8) as u8;
        if rem != 0 {
            self.current = 0;
            self.nbits = rem;
        }
    }

    /// Writes AV2 `trailing_bits(nbBits)` (AV2 v1.0.0 § 5.2.3, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-2-3`): a single `trailing_one_bit == 1` followed by `nb_bits - 1` `trailing_zero_bit == 0` bits, the inverse of [`crate::obu::parse_trailing_bits`].
    ///
    /// # Errors
    /// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
    pub fn write_trailing_bits(&mut self, nb_bits: u64) -> WriteResult<()> {
        if nb_bits == 0 {
            return Err(WriteError::EmptyTrailingBits);
        }
        self.write_bit(1)?;
        self.write_zero_bits(nb_bits - 1);
        Ok(())
    }

    /// Appends every bit `other` holds — its completed bytes and any in-progress partial byte — onto this writer, MSB-first, preserving the exact bit sequence regardless of either writer's current alignment.
    ///
    /// # Errors
    /// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
    pub fn append(&mut self, other: &BitWriter) -> WriteResult<()> {
        self.write_le(&other.bytes)?;
        if other.nbits != 0 {
            self.write_bits(u32::from(other.current), u32::from(other.nbits))?;
        }
        Ok(())
    }
    #[doc(hidden)]
    pub fn draft(&mut self, f: impl FnOnce(&mut Self) -> WriteResult<()>) -> WriteResult<()> {
        let (len, current, nbits) = (self.bytes.len(), self.current, self.nbits);
        let res = f(self);
        if res.is_err() {
            self.bytes.truncate(len);
            (self.current, self.nbits) = (current, nbits);
        }
        res
    }
    #[doc(hidden)]
    pub fn draft_aligned(
        &mut self,
        f: impl FnOnce(&mut Self) -> WriteResult<()>,
    ) -> WriteResult<()> {
        if !self.is_byte_aligned() {
            return Err(WriteError::WriterNotByteAligned);
        }
        self.draft(f)
    }

    pub(super) fn write_flag_if_seq(
        &mut self,
        cond: bool,
        val: bool,
        what: &'static str,
    ) -> WriteResult<()> {
        self.write_flag_or_seq(cond, val, false, what)
    }

    pub(super) fn write_flag_or_seq(
        &mut self,
        cond: bool,
        val: bool,
        default: bool,
        what: &'static str,
    ) -> WriteResult<()> {
        if cond {
            self.write_flag(val)
        } else {
            crate::write::error::reject_seq(val != default, what)
        }
    }

    pub(super) fn write_bits_u8_or_seq(
        &mut self,
        cond: bool,
        val: u8,
        n: u32,
        default: u8,
        what: &'static str,
    ) -> WriteResult<()> {
        if cond {
            self.write_bits_u8(val, n)
        } else {
            crate::write::error::reject_seq(val != default, what)
        }
    }

    /// Consumes the writer and returns the written bytes, zero-padding any trailing partial byte.
    #[must_use]
    pub fn into_bytes(mut self) -> Vec<u8> {
        self.align_to_byte();
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bitio::BitReader;
    use crate::test_bits::reader_at_zero;

    fn read_tu(r: &mut BitReader<'_>, mx: u32) -> u32 {
        (0..mx).find(|_| r.read_bit().unwrap() == 0).unwrap_or(mx)
    }

    #[test]
    fn bit_writer_core_encoding_and_alignment_cases() {
        let mut w = BitWriter::new();
        w.write_bit(1).unwrap();
        w.write_bits(0b011, 3).unwrap();
        w.write_bits(0b0010, 4).unwrap();
        assert!(w.is_byte_aligned());
        assert_eq!(w.into_bytes(), vec![0b1011_0010]);

        let mut w = BitWriter::new();
        w.write_flag(true).unwrap();
        w.write_flag(false).unwrap();
        assert_eq!(w.bit_len(), 2);
        assert_eq!(w.into_bytes(), vec![0b1000_0000]);

        let mut w2 = BitWriter::new();
        for f in [true, false, true] {
            w2.write_flag(f).unwrap();
        }
        let b2 = w2.into_bytes();
        let mut r = reader_at_zero(&b2);
        assert_eq!(
            (
                r.read_flag().unwrap(),
                r.read_flag().unwrap(),
                r.read_flag().unwrap()
            ),
            (true, false, true)
        );

        let mut w = BitWriter::new();
        w.write_bit(1).unwrap();
        assert!(!w.is_byte_aligned() && w.bit_len() == 1);
        w.align_to_byte();
        assert!(w.is_byte_aligned() && w.into_bytes() == vec![0b1000_0000]);

        for (value, expected) in [
            (0u32, &[0x00u8][..]),
            (127, &[0x7F]),
            (128, &[0x80, 0x01]),
            (624_485, &[0xE5, 0x8E, 0x26]),
            (u32::MAX, &[0xFF, 0xFF, 0xFF, 0xFF, 0x0F]),
        ] {
            let mut w = BitWriter::new();
            w.write_leb128(value).unwrap();
            assert_eq!(w.into_bytes(), expected, "leb128({value})");
        }

        let mut max_rg = BitWriter::new();
        max_rg.write_rg(127, 2).unwrap();
        assert_eq!(max_rg.into_bytes(), vec![0xFF, 0xFF, 0xFF, 0xFE, 0xC0]);

        for value in 0u32..5 {
            let mut w = BitWriter::new();
            w.write_ns(value, 5).unwrap();
            assert_eq!(reader_at_zero(&w.into_bytes()).read_ns(5).unwrap(), value);
        }
        for mx in [0u32, 1, 3, 7, 31] {
            for value in 0..=mx {
                let mut w = BitWriter::new();
                w.write_tu(value, mx).unwrap();
                assert_eq!(read_tu(&mut reader_at_zero(&w.into_bytes()), mx), value);
            }
        }
        let mut max_tu = BitWriter::new();
        max_tu.write_tu(7, 7).unwrap();
        assert_eq!(max_tu.bit_len(), 7);

        let mut scratch = BitWriter::new();
        scratch.write_bit(1).unwrap();
        scratch.write_bits(0b010, 3).unwrap();
        scratch.write_bits(0b1, 1).unwrap();
        let mut dest = BitWriter::new();
        dest.write_bits(0b11, 2).unwrap();
        dest.append(&scratch).unwrap();
        let b = dest.into_bytes();
        let mut r = reader_at_zero(&b);
        assert_eq!(
            (
                r.read_bits(2).unwrap(),
                r.read_bit().unwrap(),
                r.read_bits(3).unwrap(),
                r.read_bit().unwrap()
            ),
            (0b11, 1, 0b010, 1)
        );

        let mut dest = BitWriter::new();
        dest.write_bits(0b101, 3).unwrap();
        dest.append(&BitWriter::new()).unwrap();
        assert_eq!(dest.bit_len(), 3);

        for nb in 1u64..=16 {
            let mut w = BitWriter::new();
            w.write_trailing_bits(nb).unwrap();
            crate::obu::parse_trailing_bits(&mut reader_at_zero(&w.into_bytes()), nb).unwrap();
        }
        let mut one = BitWriter::new();
        one.write_trailing_bits(1).unwrap();
        assert_eq!(one.into_bytes(), vec![0b1000_0000]);
    }

    #[test]
    fn bit_writer_error_validation_cases() {
        let mut w = BitWriter::new();
        assert!(matches!(
            w.write_bit(2),
            Err(WriteError::ValueTooWide {
                value: 2,
                width_bits: 1
            })
        ));
        assert!(matches!(
            w.write_bits(0, 33),
            Err(WriteError::BitWidthTooLarge {
                requested: 33,
                max: 32
            })
        ));
        assert!(matches!(
            w.write_bits(0b1_0000, 4),
            Err(WriteError::ValueTooWide {
                value: 16,
                width_bits: 4
            })
        ));
        assert!(w.write_bits(0, 0).is_ok());
        assert!(matches!(
            w.write_bits(1, 0),
            Err(WriteError::ValueTooWide { .. })
        ));
        assert!(matches!(
            w.write_su(8, 4),
            Err(WriteError::ValueOutOfRange {
                descriptor: "su",
                value: 8
            })
        ));
        assert!(matches!(
            w.write_su(-9, 4),
            Err(WriteError::ValueOutOfRange { .. })
        ));
        assert!(matches!(
            w.write_su(0, 0),
            Err(WriteError::BitWidthTooLarge { .. })
        ));
        assert!(matches!(
            w.write_su(0, 33),
            Err(WriteError::BitWidthTooLarge { .. })
        ));
        assert!(matches!(
            w.write_uvlc(u32::MAX),
            Err(WriteError::ValueOutOfRange {
                descriptor: "uvlc",
                ..
            })
        ));
        assert!(matches!(
            w.write_svlc(i32::MIN),
            Err(WriteError::ValueOutOfRange {
                descriptor: "svlc",
                ..
            })
        ));
        assert!(matches!(
            w.write_le_u64(0, 9),
            Err(WriteError::ByteWidthTooLarge {
                requested: 9,
                max: 8
            })
        ));
        assert!(matches!(
            w.write_le_u64(0x1_00, 1),
            Err(WriteError::ValueTooWide {
                value: 256,
                width_bits: 8
            })
        ));
        assert!(matches!(
            w.write_ns(0, 0),
            Err(WriteError::ZeroWidth { descriptor: "ns" })
        ));
        assert!(matches!(
            w.write_ns(5, 5),
            Err(WriteError::ValueOutOfRange {
                descriptor: "ns",
                value: 5
            })
        ));
        assert!(matches!(
            w.write_rg(0, 33),
            Err(WriteError::BitWidthTooLarge {
                requested: 33,
                max: 32
            })
        ));
        assert!(matches!(
            w.write_rg(128, 2),
            Err(WriteError::ValueOutOfRange {
                descriptor: "rg",
                value: 128
            })
        ));
        assert!(matches!(
            w.write_tu(8, 7),
            Err(WriteError::ValueOutOfRange {
                descriptor: "tu",
                value: 8
            })
        ));
        assert_eq!(w.bit_len(), 0);
        assert!(w.write_uvlc(u32::MAX - 1).is_ok());
        assert!(w.write_svlc(i32::MIN + 1).is_ok());
        assert!(matches!(
            BitWriter::new().write_trailing_bits(0),
            Err(WriteError::EmptyTrailingBits)
        ));
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use crate::bitio::BitReader;
    use crate::test_bits::reader_at_zero;
    use proptest::prelude::*;

    fn read_tu(r: &mut BitReader<'_>, mx: u32) -> u32 {
        (0..mx).find(|_| r.read_bit().unwrap() == 0).unwrap_or(mx)
    }

    fn written(f: impl FnOnce(&mut BitWriter)) -> Vec<u8> {
        let mut w = BitWriter::new();
        f(&mut w);
        w.into_bytes()
    }

    proptest! {
        #[test]
        fn roundtrip_primitives_and_append(
            p1 in (any::<u32>(), 0u32..=32, any::<i64>(), 1u32..=32, 0u32..=(u32::MAX - 1), (i32::MIN + 1)..=i32::MAX),
            p2 in (any::<u64>(), 0u32..=8, prop_oneof![1u32..=100_000, (1u32 << 31)..=u32::MAX], any::<u32>(), 0u32..32, 0u32..=64),
            nb in 1u64..=512,
            a_bits in proptest::collection::vec(0u8..=1, 0..40),
            b_bits in proptest::collection::vec(0u8..=1, 0..40),
        ) {
            let (raw, n, raw_su, n_su, uvlc, svlc) = p1;
            let (raw64, n8, ns_n, frac, q, mx) = p2;
            let bits_val = if n == 32 { raw } else { raw & ((1u32 << n) - 1) };
            prop_assert_eq!(reader_at_zero(&written(|w| w.write_bits(bits_val, n).unwrap())).read_bits(n).unwrap(), bits_val);

            let sign = 1i64 << (n_su - 1);
            let su_val = (-sign + raw_su.rem_euclid(sign * 2)) as i32;
            prop_assert_eq!(reader_at_zero(&written(|w| w.write_su(su_val, n_su).unwrap())).read_su(n_su).unwrap(), su_val);
            prop_assert_eq!(reader_at_zero(&written(|w| w.write_uvlc(uvlc).unwrap())).read_uvlc().unwrap(), uvlc);
            prop_assert_eq!(reader_at_zero(&written(|w| w.write_svlc(svlc).unwrap())).read_svlc().unwrap(), svlc);

            let le_val = if n8 == 8 { raw64 } else { raw64 & ((1u64 << (8 * n8)) - 1) };
            let le_bytes = written(|w| w.write_le_u64(le_val, n8).unwrap());
            prop_assert_eq!(le_bytes.as_slice(), &le_val.to_le_bytes()[..n8 as usize]);
            prop_assert_eq!(reader_at_zero(&written(|w| w.write_leb128(raw).unwrap())).read_leb128().unwrap(), raw);

            let ns_val = (((u64::from(frac) * u64::from(ns_n)) >> 32) as u32).min(ns_n - 1);
            prop_assert_eq!(reader_at_zero(&written(|w| w.write_ns(ns_val, ns_n).unwrap())).read_ns(ns_n).unwrap(), ns_val);

            let rem = match n { 0 => 0, 32 => raw, _ => raw & ((1u32 << n) - 1) };
            let rg_val = (u64::from(q) << n).checked_add(u64::from(rem)).and_then(|v| u32::try_from(v).ok()).unwrap_or(rem);
            prop_assert_eq!(reader_at_zero(&written(|w| w.write_rg(rg_val, n).unwrap())).read_rg(n).unwrap(), rg_val);

            let tu_val = (((u64::from(frac) * (u64::from(mx) + 1)) >> 32) as u32).min(mx);
            prop_assert_eq!(read_tu(&mut reader_at_zero(&written(|w| w.write_tu(tu_val, mx).unwrap())), mx), tu_val);
            prop_assert!(crate::obu::parse_trailing_bits(&mut reader_at_zero(&written(|w| w.write_trailing_bits(nb).unwrap())), nb).is_ok());

            let bytes = written(|dest| {
                for &b in &a_bits { dest.write_bit(b).unwrap(); }
                let mut scratch = BitWriter::new();
                for &b in &b_bits { scratch.write_bit(b).unwrap(); }
                dest.append(&scratch).unwrap();
            });
            let mut r = reader_at_zero(&bytes);
            for &expected in a_bits.iter().chain(b_bits.iter()) {
                prop_assert_eq!(r.read_bit().unwrap(), expected);
            }
        }
        #[test]
        fn writer_never_panics(value in any::<u32>(), signed in any::<i32>(), n in 0u32..=64) {
            let mut w = BitWriter::new();
            let _ = w.write_bits(value, n);
            let _ = w.write_bits_u8(value as u8, n);
            let _ = w.write_su(signed, n);
            let _ = w.write_uvlc(value);
            let _ = w.write_svlc(signed);
            let _ = w.write_le_u64(u64::from(value), n);
            let _ = w.write_leb128(value);
            let _ = w.write_ns(value, n);
            let _ = w.write_rg(value, n.min(32));
            let _ = w.write_tu(value % 130, 64);
            w.align_to_byte();
        }
    }
}
