// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 padding OBU syntax model (AV2 v1.0.0 § 5.16 / § 6.15).

use crate::bitio::BitReader;
use crate::error::{Error, PaddingErrorKind, Result};
use crate::obu::parse_trailing_bits_with_reader;
use crate::span::{BitOffset, BitSpan, ByteOffset};
use crate::syntax::{
    NoopObserver, ScopeKind, SyntaxDescriptor, SyntaxErrorRef, SyntaxFieldRead, SyntaxObserver,
    SyntaxReader, SyntaxValue,
};
pub_structs! {
    /// Parsed `padding_obu()` syntax (AV2 § 5.16).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct PaddingObu {
        /// Number of `obu_padding_byte` values: the bytes before the last one that is not 0.
        pub padding_len: usize,
        /// Bytes from the last byte that is not 0 to the end of the payload.
        pub trailing_len: usize,
    }
}
/// Parses `padding_obu()` from `payload` (AV2 § 5.16 / § 6.15).
///
/// # Errors
/// Returns [`Error::InvalidPadding`] for an all-zero payload or invalid trailing bits.
pub fn parse_padding_obu(payload: &[u8], payload_offset: ByteOffset) -> Result<PaddingObu> {
    parse_padding_obu_impl(payload, payload_offset, &mut NoopObserver)
}
pub(crate) fn parse_padding_obu_impl<O: SyntaxObserver>(
    payload: &[u8],
    payload_offset: ByteOffset,
    observer: &mut O,
) -> Result<PaddingObu> {
    observer.enter_scope(ScopeKind::Structure {
        name: "padding_obu",
        spec_section: Some("5.16"),
    });
    let result = parse_padding_obu_body(payload, payload_offset, observer);
    observer.exit_scope();
    result
}
fn parse_padding_obu_body<O: SyntaxObserver>(
    payload: &[u8],
    payload_offset: ByteOffset,
    observer: &mut O,
) -> Result<PaddingObu> {
    if payload.is_empty() {
        return Ok(PaddingObu {
            padding_len: 0,
            trailing_len: 0,
        });
    }
    let Some(padding_len) = payload.iter().rposition(|&byte| byte != 0) else {
        let error = Error::InvalidPadding {
            offset: payload_offset,
            bit_offset: BitOffset::from_bits(0),
            kind: PaddingErrorKind::AllZeroPayload,
        };
        observer.on_error(SyntaxErrorRef {
            bit_offset: 0,
            field: Some("obu_padding_byte"),
            error: &error,
        });
        return Err(error);
    };
    if padding_len > 0 {
        observer.on_field_read(SyntaxFieldRead {
            name: "obu_padding_byte",
            descriptor: SyntaxDescriptor::Bytes(padding_len),
            value: SyntaxValue::Bytes { len: padding_len },
            span: BitSpan::new(0, (padding_len as u64).saturating_mul(8)),
        });
    }
    let trailing = &payload[padding_len..];
    let trailing_len = trailing.len();
    let mut reader = BitReader::new(trailing, payload_offset.saturating_add(padding_len as u64));
    let mut sr = SyntaxReader::with_origin(
        &mut reader,
        payload_offset.get().saturating_mul(8),
        observer,
    );
    if let Err(err) =
        parse_trailing_bits_with_reader(&mut sr, (trailing_len as u64).saturating_mul(8))
    {
        let Error::InvalidTrailingBits {
            offset, bit_offset, ..
        } = err
        else {
            return Err(err);
        };
        return Err(Error::InvalidPadding {
            offset,
            bit_offset,
            kind: PaddingErrorKind::InvalidTrailingBits,
        });
    }
    Ok(PaddingObu {
        padding_len,
        trailing_len,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn padding_valid_and_rejected_cases() {
        for (buf, pad, trail) in [
            (&[][..], 0, 0),
            (&[0x80], 0, 1),
            (&[0xDE, 0xAD, 0xBE, 0x80], 3, 1),
            (&[0xFF, 0x80], 1, 1),
        ] {
            let p = parse_padding_obu(buf, ByteOffset::new(1)).unwrap();
            assert_eq!((p.padding_len, p.trailing_len), (pad, trail));
        }
        assert!(matches!(
            parse_padding_obu(&[0, 0, 0], ByteOffset::new(1)),
            Err(Error::InvalidPadding {
                kind: PaddingErrorKind::AllZeroPayload,
                ..
            })
        ));
        for bad in [&[0x40u8][..], &[0xC0]] {
            assert!(matches!(
                parse_padding_obu(bad, ByteOffset::new(1)),
                Err(Error::InvalidPadding {
                    kind: PaddingErrorKind::InvalidTrailingBits,
                    ..
                })
            ));
        }
    }
}
#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;
    proptest! {
        #[test]
        fn padding_parser_never_panics(data in proptest::collection::vec(any::<u8>(), 0..128)) {
            let _ = parse_padding_obu(&data, ByteOffset::new(0));
        }
    }
}
