// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame-size helpers for the frame-header core parser (AV2 § 5.18.4).

#[cfg(any(test, feature = "bitstream-writer"))]
use crate::bitio::BitReader;
use crate::error::Result;
use crate::syntax::{SyntaxObserver, SyntaxReader};
/// Frame luma dimensions derived from `frame_size()` (AV2 § 5.18.4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[non_exhaustive]
pub struct FrameSize {
    /// `FrameWidth` in luma samples.
    pub width: u32,
    /// `FrameHeight` in luma samples.
    pub height: u32,
}
impl FrameSize {
    /// Creates a [`FrameSize`] from already-derived luma dimensions.
    #[must_use]
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }
}
/// `CeilLog2(x)` (AV2 § 4.8).
#[inline]
#[must_use]
pub const fn ceil_log2(x: u32) -> u32 {
    if x < 2 {
        0
    } else {
        u32::BITS - (x - 1).leading_zeros()
    }
}
/// `FloorLog2(x)` (AV2 § 4.7), with `FloorLog2(0) == 0`.
#[inline]
#[must_use]
pub const fn floor_log2(x: u64) -> u32 {
    if x < 2 { 0 } else { x.ilog2() }
}
/// `FloorLog2(x)` (AV2 § 4.7) for `u32`, with `FloorLog2(0) == 0`.
#[inline]
#[must_use]
pub const fn floor_log2_u32(x: u32) -> u32 {
    if x < 2 { 0 } else { x.ilog2() }
}
#[cfg(any(test, feature = "bitstream-writer"))]
#[doc(hidden)]
pub fn parse_frame_size(
    reader: &mut BitReader<'_>,
    frame_size_override_flag: bool,
    frame_width_bits: u32,
    frame_height_bits: u32,
    default_dims: Option<(u32, u32)>,
) -> Result<Option<FrameSize>> {
    SyntaxReader::with_noop(reader, |sr| {
        parse_frame_size_with_reader(
            sr,
            frame_size_override_flag,
            frame_width_bits,
            frame_height_bits,
            default_dims,
        )
    })
}
pub(crate) fn parse_frame_size_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    frame_size_override_flag: bool,
    frame_width_bits: u32,
    frame_height_bits: u32,
    default_dims: Option<(u32, u32)>,
) -> Result<Option<FrameSize>> {
    sr.in_struct("frame_size", Some("5.18.4.1"), |sr| {
        if frame_size_override_flag {
            let w = sr.read_bits("frame_width_minus_1", frame_width_bits)?;
            let h = sr.read_bits("frame_height_minus_1", frame_height_bits)?;
            Ok(Some(FrameSize::new(
                w.saturating_add(1),
                h.saturating_add(1),
            )))
        } else {
            if let Some((w, h)) = default_dims {
                sr.inferred_u64(
                    "frame_width_minus_1",
                    "!frame_size_override_flag",
                    u64::from(w.saturating_sub(1)),
                );
                sr.inferred_u64(
                    "frame_height_minus_1",
                    "!frame_size_override_flag",
                    u64::from(h.saturating_sub(1)),
                );
            } else {
                sr.absents(
                    "!frame_size_override_flag",
                    &["frame_width_minus_1", "frame_height_minus_1"],
                );
            }
            Ok(default_dims.map(|(w, h)| FrameSize::new(w, h)))
        }
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;
    use crate::test_bits::{bits_bytes, reader_at_zero, tbits};
    #[test]
    fn floor_log2_matches_spec_definition() {
        for (x, exp) in [(0, 0), (1, 0), (2, 1), (3, 2), (4, 2), (8, 3), (16, 4)] {
            assert_eq!(ceil_log2(x), exp);
        }
        for (x, exp) in [(0, 0), (1, 0), (2, 1), (4096, 12), (4095, 11)] {
            assert_eq!(floor_log2(x), exp);
        }
        for (x, exp) in [(0, 0), (1, 0), (2, 1), (4096, 12), (u32::MAX, 31)] {
            assert_eq!(floor_log2_u32(x), exp);
        }
    }
    #[test]
    fn frame_size_cases() {
        let ov = bits_bytes(|b| {
            tbits! { b; f(1919, 12), f(1079, 12) }
        });
        for (data, flag, defs, exp, bits) in [
            (
                &ov[..],
                true,
                Some((4096, 4096)),
                Some(FrameSize::new(1920, 1080)),
                24,
            ),
            (
                &[][..],
                false,
                Some((640, 480)),
                Some(FrameSize::new(640, 480)),
                0,
            ),
            (&[0xffu8; 4][..], false, None, None, 0),
        ] {
            let mut r = reader_at_zero(data);
            assert_eq!(
                (
                    parse_frame_size(&mut r, flag, 12, 12, defs).unwrap(),
                    r.consumed_bits()
                ),
                (exp, bits)
            );
        }
        let short = bits_bytes(|b| {
            b.f(0, 12);
        });
        assert!(matches!(
            parse_frame_size(&mut reader_at_zero(&short), true, 12, 12, None),
            Err(Error::UnexpectedEof { .. })
        ));
    }
}
