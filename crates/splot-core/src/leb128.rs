// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 LEB128 unsigned-integer parsing (AV2 § 4.11.6).

use crate::error::{Error, Leb128ErrorKind, Result};
use crate::span::ByteOffset;
pub_structs! {
    /// Decoded LEB128 value and byte count.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Leb128 {
        /// Decoded integer.
        pub value: u32,
        /// Length of the code, 1 to 8 bytes.
        pub bytes_read: u8,
    }
}
/// Reads a LEB128 value from `input` starting at `start` (AV2 § 4.11.6).
///
/// # Errors
/// Returns [`Error::UnexpectedEof`] or [`Error::InvalidLeb128`].
pub fn read_leb128(input: &[u8], start: ByteOffset) -> Result<Leb128> {
    let idx = usize::try_from(start.get()).map_err(|_| Error::InvalidLeb128 {
        offset: start,
        kind: Leb128ErrorKind::StartOffsetOverflow,
    })?;
    read_leb128_slice(input.get(idx..).unwrap_or_default(), start)
}
pub(crate) fn read_leb128_slice(slice: &[u8], base_offset: ByteOffset) -> Result<Leb128> {
    let mut value: u64 = 0;
    for i in 0..8u8 {
        let Some(&byte) = slice.get(usize::from(i)) else {
            return Err(Error::UnexpectedEof {
                offset: base_offset.saturating_add(u64::from(i)),
                needed: 1,
            });
        };
        value |= u64::from(byte & 0x7f) << (u32::from(i) * 7);
        if byte & 0x80 == 0 {
            let value = u32::try_from(value).map_err(|_| Error::InvalidLeb128 {
                offset: base_offset,
                kind: Leb128ErrorKind::ValueOverflow,
            })?;
            return Ok(Leb128 {
                value,
                bytes_read: i + 1,
            });
        }
    }
    Err(Error::InvalidLeb128 {
        offset: base_offset.saturating_add(7),
        kind: Leb128ErrorKind::TooManyBytes,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn leb128_decoding_and_error_cases() {
        let at0 = |b| read_leb128(b, ByteOffset::new(0));
        for (bytes, value, bytes_read) in [
            (&[0x00u8][..], 0u32, 1u8),
            (&[0x7f], 127, 1),
            (&[0x80, 0x01], 128, 2),
            (&[0xe5, 0x8e, 0x26], 624_485, 3),
            (&[0x80, 0x00], 0, 2),
        ] {
            assert_eq!(at0(bytes).unwrap(), Leb128 { value, bytes_read });
        }
        assert!(matches!(
            at0(&[0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x01]),
            Err(Error::InvalidLeb128 { .. })
        ));
        assert!(matches!(
            at0(&[0x80, 0x80, 0x80, 0x80, 0x10]),
            Err(Error::InvalidLeb128 { .. })
        ));
        for eof in [&[0x80u8][..], &[]] {
            assert!(matches!(at0(eof), Err(Error::UnexpectedEof { .. })));
        }
        assert_eq!(
            read_leb128(&[0xff, 0x05], ByteOffset::new(1)).unwrap(),
            Leb128 {
                value: 5,
                bytes_read: 1
            }
        );
    }
}
