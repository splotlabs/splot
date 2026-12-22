// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Container-aware AV2 bitstream input parsing.

use crate::Error;
use crate::annexb::{ObuEnvelope, PartialParse, parse_annex_b_obus_partial_at};
use crate::ivf::{IvfError, IvfFrame, IvfHeader, IvfWarning, is_ivf, parse_ivf_partial};
use serde::{Deserialize, Serialize};
pub_enums! {
    /// Detected input container format.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum BitstreamFormat {
        /// OBUs, each with a length prefix, without a container.
        AnnexB,
        /// IVF file with Annex B data in each frame.
        Ivf,
    }
}
/// Parsed input in either supported container format.
#[derive(Debug)]
pub enum ParsedBitstream<'a> {
    /// Raw Annex B parse.
    AnnexB(PartialParse<'a>),
    /// IVF container parse.
    Ivf(ParsedIvfBitstream<'a>),
}
impl ParsedBitstream<'_> {
    /// Returns the detected input format.
    #[must_use]
    pub const fn format(&self) -> BitstreamFormat {
        match self {
            Self::AnnexB(_) => BitstreamFormat::AnnexB,
            Self::Ivf(_) => BitstreamFormat::Ivf,
        }
    }
}
pub_structs! {
    /// Parsed IVF container with each frame payload parsed as Annex B.
    #[derive(Debug)]
    pub struct ParsedIvfBitstream<'a> {
        /// File header; `None` when it did not parse.
        pub header: Option<IvfHeader>,
        /// Frames before the first container error.
        pub frames: Vec<ParsedIvfFrame<'a>>,
        /// Container problems that did not stop the parse.
        pub warnings: Vec<IvfWarning>,
        /// Container problem that stopped the parse.
        pub error: Option<IvfError>,
    }
    /// One IVF frame plus the result of parsing its payload as Annex B.
    #[derive(Debug)]
    pub struct ParsedIvfFrame<'a> {
        /// IVF frame record.
        pub frame: IvfFrame<'a>,
        /// OBUs before the first error in the payload.
        pub obus: Vec<ObuEnvelope<'a>>,
        /// Annex B problem that stopped the parse of the payload.
        pub error: Option<Error>,
    }
}
/// Parses `input` as IVF when it starts with `DKIF`, otherwise as raw Annex B.
#[must_use]
pub fn parse_bitstream_partial(input: &[u8]) -> ParsedBitstream<'_> {
    if is_ivf(input) {
        let p = parse_ivf_partial(input);
        let frames = p
            .frames
            .into_iter()
            .map(|frame| {
                let pay = parse_annex_b_obus_partial_at(frame.payload, frame.payload_offset);
                ParsedIvfFrame {
                    frame,
                    obus: pay.obus,
                    error: pay.error,
                }
            })
            .collect();
        return ParsedBitstream::Ivf(ParsedIvfBitstream {
            header: p.header,
            frames,
            warnings: p.warnings,
            error: p.error,
        });
    }
    ParsedBitstream::AnnexB(parse_annex_b_obus_partial_at(
        input,
        crate::span::ByteOffset::new(0),
    ))
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::ByteOffset;
    use crate::test_support::ivf_with_frame;
    use crate::types::ObuType;
    #[test]
    fn detects_raw_annex_b() {
        let parsed = parse_bitstream_partial(&[0x01, 0x08]);
        assert!(matches!(parsed, ParsedBitstream::AnnexB(_)));
        let ParsedBitstream::AnnexB(raw) = parsed else {
            return;
        };
        assert_eq!(raw.obus.len(), 1);
        assert_eq!(raw.obus[0].offset, ByteOffset::new(1));
    }
    #[test]
    fn detects_ivf_and_preserves_obu_offsets() {
        let data = ivf_with_frame(&[0x01, 0x08]);
        let parsed = parse_bitstream_partial(&data);
        assert!(matches!(parsed, ParsedBitstream::Ivf(_)));
        let ParsedBitstream::Ivf(ivf) = parsed else {
            return;
        };
        assert!(ivf.error.is_none());
        assert_eq!(ivf.frames.len(), 1);
        assert_eq!(ivf.frames[0].frame.payload_offset, ByteOffset::new(44));
        assert_eq!(ivf.frames[0].obus.len(), 1);
        assert_eq!(ivf.frames[0].obus[0].offset, ByteOffset::new(45));
        assert_eq!(
            ivf.frames[0].obus[0].header.obu_type,
            ObuType::TemporalDelimiter
        );
    }
    #[test]
    fn records_annex_b_error_inside_ivf_frame() {
        let data = ivf_with_frame(&[0x05, 0x08]);
        let parsed = parse_bitstream_partial(&data);
        assert!(matches!(parsed, ParsedBitstream::Ivf(_)));
        let ParsedBitstream::Ivf(ivf) = parsed else {
            return;
        };
        assert!(ivf.error.is_none());
        assert_eq!(ivf.frames[0].obus.len(), 0);
        assert!(matches!(
            ivf.frames[0].error,
            Some(Error::ObuPayloadOutOfRange {
                offset,
                size: 5,
                remaining: 1
            }) if offset == ByteOffset::new(45)
        ));
    }
    #[test]
    fn parsers_never_panic_on_arbitrary_input() {
        for len in 0..128 {
            let bytes = vec![0x80; len];
            let _ = parse_bitstream_partial(&bytes);
        }
    }
}
#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;
    proptest! {
        #[test]
        fn bitstream_parser_never_panics(data in proptest::collection::vec(any::<u8>(), 0..2048)) {
            let _ = parse_bitstream_partial(&data);
        }
        #[test]
        fn ivf_detected_bitstream_parser_never_panics(
            tail in proptest::collection::vec(any::<u8>(), 0..2048)
        ) {
            let mut data = Vec::with_capacity(4 + tail.len());
            data.extend_from_slice(b"DKIF");
            data.extend_from_slice(&tail);
            let _ = parse_bitstream_partial(&data);
        }
    }
}
