// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Maps `splot_core` payload-boundary syntax errors to stable validator diagnostics.

use splot_core::error::{
    AtlasSegmentErrorKind as Atlas, ByteAlignmentErrorKind, Error, LayerConfigRecordErrorKind,
    MetadataErrorKind as Meta, PaddingErrorKind as Pad, SequenceHeaderErrorKind as Seq,
    TileParamsErrorKind as Tile, TrailingBitsErrorKind as Trail,
};

use crate::diagnostic::Diagnostic;

#[must_use]
pub(crate) fn syntax_error_diagnostic(error: &Error) -> Option<Diagnostic> {
    let (rule, sec, msg, off, bit) = match error {
        Error::InvalidTrailingBits {
            offset,
            bit_offset,
            kind,
        } => {
            let rule = match kind {
                Trail::Empty => "trailing-bits/empty",
                Trail::MissingOneBit => "trailing-bits/missing-one-bit",
                Trail::ZeroBitNotZero => "trailing-bits/zero-bit-not-zero",
            };
            (rule, "6.2.3", kind.to_string(), *offset, *bit_offset)
        }
        Error::InvalidByteAlignment {
            offset,
            bit_offset,
            kind,
        } => {
            let ByteAlignmentErrorKind::ZeroBitNotZero = kind;
            (
                "byte-alignment/zero-bit-not-zero",
                "6.2.4",
                kind.to_string(),
                *offset,
                *bit_offset,
            )
        }
        Error::InvalidSequenceHeader {
            offset,
            bit_offset,
            kind,
        } => {
            let (rule, sec) = match kind {
                Seq::SeqHeaderIdOutOfRange => {
                    ("sequence-header/seq-header-id-out-of-range", "6.4.1")
                }
                Seq::ChromaFormatOutOfRange => {
                    ("sequence-header/chroma-format-out-of-range", "6.4.1")
                }
                Seq::BitDepthOutOfRange => ("sequence-header/bit-depth-out-of-range", "6.4.1"),
                Seq::SeqMaxMlayerCountOutOfRange => {
                    ("sequence-header/seq-max-mlayer-count-out-of-range", "6.4.1")
                }
                Seq::CropLeftOutOfRange => ("sequence-header/crop-left-out-of-range", "6.4.1"),
                Seq::CropRightOutOfRange => ("sequence-header/crop-right-out-of-range", "6.4.1"),
                Seq::CropTopOutOfRange => ("sequence-header/crop-top-out-of-range", "6.4.1"),
                Seq::CropBottomOutOfRange => ("sequence-header/crop-bottom-out-of-range", "6.4.1"),
                Seq::TimingNumUnitsZero => ("sequence-header/timing-num-units-zero", "6.4.1"),
                Seq::TimingDisplayTickZero => {
                    ("sequence-header/timing-display-tick-zero", "6.4.12")
                }
                Seq::TimingTimeScaleZero => ("sequence-header/timing-time-scale-zero", "6.4.12"),
                Seq::TimingNumTicksOutOfRange => (
                    "sequence-header/timing-num-ticks-per-picture-out-of-range",
                    "6.4.12",
                ),
            };
            (rule, sec, kind.to_string(), *offset, *bit_offset)
        }
        Error::InvalidTileParams {
            offset,
            bit_offset,
            kind,
        } => {
            let rule = match kind {
                Tile::TileColsOutOfRange => "tile-params/tile-cols-out-of-range",
                Tile::TileRowsOutOfRange => "tile-params/tile-rows-out-of-range",
            };
            (rule, "6.17.7.2", kind.to_string(), *offset, *bit_offset)
        }
        Error::InvalidObuExtension { offset, bit_offset } => (
            "obu-header/extension-flag-not-zero",
            "6.2.1",
            "obu_extension_flag must be 0 in this specification version".to_owned(),
            *offset,
            *bit_offset,
        ),
        Error::InvalidLayerConfigRecord {
            offset,
            bit_offset,
            kind,
        } => {
            let LayerConfigRecordErrorKind::PayloadSizeOverflow = kind;
            (
                "lcr/payload-size-overflow",
                "6.8.6",
                kind.to_string(),
                *offset,
                *bit_offset,
            )
        }
        Error::InvalidAtlasSegment {
            offset,
            bit_offset,
            kind,
        } => {
            let (rule, sec) = match kind {
                Atlas::ModeOutOfRange => ("atlas/segment-mode-out-of-range", "6.9"),
                Atlas::MultistreamRequiresGlobalXlayer => {
                    ("atlas/multistream-requires-global-xlayer", "6.9")
                }
                Atlas::DuplicateInputStreamId => ("atlas/duplicate-input-stream-id", "6.9.6"),
                Atlas::RegionDimensionOutOfRange => {
                    ("atlas/region-dimension-out-of-range", "6.9.3.1")
                }
                Atlas::SegmentCountOutOfRange => ("atlas/segment-count-out-of-range", "6.9.6"),
            };
            (rule, sec, kind.to_string(), *offset, *bit_offset)
        }
        Error::InvalidQuantizerMatrix {
            offset,
            bit_offset,
            quant_delta,
        } => (
            "qm/quant-delta-out-of-range",
            "6.4.11",
            format!("quant_delta {quant_delta} must be in -128..=127"),
            *offset,
            *bit_offset,
        ),
        Error::InvalidPadding {
            offset,
            bit_offset,
            kind,
        } => {
            let rule = match kind {
                Pad::AllZeroPayload => "padding/all-zero-payload",
                Pad::InvalidTrailingBits => "padding/invalid-trailing-bits",
            };
            (rule, "5.16", kind.to_string(), *offset, *bit_offset)
        }
        Error::InvalidMetadata {
            offset,
            bit_offset,
            kind,
        } => {
            let (rule, sec) = match kind {
                Meta::UnitPayloadUnderflow => ("metadata/unit-payload-underflow", "6.16.1"),
                Meta::GroupUnitCountTooLarge => ("metadata/group-unit-count-too-large", "6.16.3"),
                Meta::GroupHeaderUnderflow => ("metadata/group-header-underflow", "6.16.3"),
            };
            (rule, sec, kind.to_string(), *offset, *bit_offset)
        }
        _ => return None,
    };
    Some(
        Diagnostic::error(rule, msg)
            .with_spec_section(sec)
            .with_byte_offset(off)
            .with_bit_offset(bit),
    )
}

pub(crate) fn payload_parse_error_diagnostic(
    error: &Error,
    spec_section: &'static str,
) -> Diagnostic {
    let mut d = Diagnostic::error("bitstream/parse-error", error.to_string())
        .with_spec_section(spec_section);
    if let Some(offset) = error.byte_offset() {
        d = d.with_byte_offset(offset);
    }
    if let Some(bit_offset) = error.bit_offset() {
        d = d.with_bit_offset(bit_offset);
    }
    d
}

#[cfg(test)]
mod tests {
    use super::*;
    use splot_core::span::{BitOffset, ByteOffset};
    #[test]
    fn syntax_error_diagnostic_maps_known_error_families() {
        let b = ByteOffset::new;
        let bit = BitOffset::from_bits;
        let cases = [
            (
                Error::InvalidTrailingBits {
                    offset: b(3),
                    bit_offset: bit(1),
                    kind: Trail::ZeroBitNotZero,
                },
                "trailing-bits/zero-bit-not-zero",
                "6.2.3",
                3,
                1,
            ),
            (
                Error::InvalidByteAlignment {
                    offset: b(7),
                    bit_offset: bit(5),
                    kind: ByteAlignmentErrorKind::ZeroBitNotZero,
                },
                "byte-alignment/zero-bit-not-zero",
                "6.2.4",
                7,
                5,
            ),
            (
                Error::InvalidObuExtension {
                    offset: b(9),
                    bit_offset: bit(3),
                },
                "obu-header/extension-flag-not-zero",
                "6.2.1",
                9,
                3,
            ),
            (
                Error::InvalidSequenceHeader {
                    offset: b(4),
                    bit_offset: bit(0),
                    kind: Seq::TimingDisplayTickZero,
                },
                "sequence-header/timing-display-tick-zero",
                "6.4.12",
                4,
                0,
            ),
            (
                Error::InvalidSequenceHeader {
                    offset: b(4),
                    bit_offset: bit(0),
                    kind: Seq::TimingTimeScaleZero,
                },
                "sequence-header/timing-time-scale-zero",
                "6.4.12",
                4,
                0,
            ),
            (
                Error::InvalidSequenceHeader {
                    offset: b(4),
                    bit_offset: bit(0),
                    kind: Seq::TimingNumTicksOutOfRange,
                },
                "sequence-header/timing-num-ticks-per-picture-out-of-range",
                "6.4.12",
                4,
                0,
            ),
            (
                Error::InvalidSequenceHeader {
                    offset: b(11),
                    bit_offset: bit(2),
                    kind: Seq::ChromaFormatOutOfRange,
                },
                "sequence-header/chroma-format-out-of-range",
                "6.4.1",
                11,
                2,
            ),
            (
                Error::InvalidTileParams {
                    offset: b(13),
                    bit_offset: bit(4),
                    kind: Tile::TileColsOutOfRange,
                },
                "tile-params/tile-cols-out-of-range",
                "6.17.7.2",
                13,
                4,
            ),
            (
                Error::InvalidTileParams {
                    offset: b(13),
                    bit_offset: bit(4),
                    kind: Tile::TileRowsOutOfRange,
                },
                "tile-params/tile-rows-out-of-range",
                "6.17.7.2",
                13,
                4,
            ),
        ];
        for (error, rule_id, section, byte, bit_off) in cases {
            let d = syntax_error_diagnostic(&error).unwrap();
            assert_eq!(d.rule_id, rule_id);
            assert_eq!(d.spec_section.as_deref(), Some(section));
            assert_eq!(d.byte_offset, Some(b(byte)));
            assert_eq!(d.bit_offset, Some(bit(bit_off)));
        }
    }
}
