// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Maps `splot_core` payload-boundary syntax errors to stable validator diagnostics.

use splot_core::error::{
    AtlasSegmentErrorKind, ByteAlignmentErrorKind, Error, LayerConfigRecordErrorKind,
    MetadataErrorKind, PaddingErrorKind, SequenceHeaderErrorKind, TileParamsErrorKind,
    TrailingBitsErrorKind,
};
use splot_core::span::{BitOffset, ByteOffset};

use crate::diagnostic::Diagnostic;

fn located(
    rule_id: &'static str,
    spec_section: &'static str,
    message: impl Into<String>,
    offset: ByteOffset,
    bit_offset: BitOffset,
) -> Diagnostic {
    Diagnostic::error(rule_id, message)
        .with_spec_section(spec_section)
        .with_byte_offset(offset)
        .with_bit_offset(bit_offset)
}

#[must_use]
pub(crate) fn syntax_error_diagnostic(error: &Error) -> Option<Diagnostic> {
    let (rule_id, section, message, offset, bit_offset) = match error {
        Error::InvalidTrailingBits {
            offset,
            bit_offset,
            kind,
        } => {
            let rule = match kind {
                TrailingBitsErrorKind::Empty => "trailing-bits/empty",
                TrailingBitsErrorKind::MissingOneBit => "trailing-bits/missing-one-bit",
                TrailingBitsErrorKind::ZeroBitNotZero => "trailing-bits/zero-bit-not-zero",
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
                SequenceHeaderErrorKind::SeqHeaderIdOutOfRange => {
                    ("sequence-header/seq-header-id-out-of-range", "6.4.1")
                }
                SequenceHeaderErrorKind::ChromaFormatOutOfRange => {
                    ("sequence-header/chroma-format-out-of-range", "6.4.1")
                }
                SequenceHeaderErrorKind::BitDepthOutOfRange => {
                    ("sequence-header/bit-depth-out-of-range", "6.4.1")
                }
                SequenceHeaderErrorKind::SeqMaxMlayerCountOutOfRange => {
                    ("sequence-header/seq-max-mlayer-count-out-of-range", "6.4.1")
                }
                SequenceHeaderErrorKind::CropLeftOutOfRange => {
                    ("sequence-header/crop-left-out-of-range", "6.4.1")
                }
                SequenceHeaderErrorKind::CropRightOutOfRange => {
                    ("sequence-header/crop-right-out-of-range", "6.4.1")
                }
                SequenceHeaderErrorKind::CropTopOutOfRange => {
                    ("sequence-header/crop-top-out-of-range", "6.4.1")
                }
                SequenceHeaderErrorKind::CropBottomOutOfRange => {
                    ("sequence-header/crop-bottom-out-of-range", "6.4.1")
                }
                SequenceHeaderErrorKind::TimingNumUnitsZero => {
                    ("sequence-header/timing-num-units-zero", "6.4.1")
                }
                SequenceHeaderErrorKind::TimingDisplayTickZero => {
                    ("sequence-header/timing-display-tick-zero", "6.4.12")
                }
                SequenceHeaderErrorKind::TimingTimeScaleZero => {
                    ("sequence-header/timing-time-scale-zero", "6.4.12")
                }
                SequenceHeaderErrorKind::TimingNumTicksOutOfRange => (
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
                TileParamsErrorKind::TileColsOutOfRange => "tile-params/tile-cols-out-of-range",
                TileParamsErrorKind::TileRowsOutOfRange => "tile-params/tile-rows-out-of-range",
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
                AtlasSegmentErrorKind::ModeOutOfRange => ("atlas/segment-mode-out-of-range", "6.9"),
                AtlasSegmentErrorKind::MultistreamRequiresGlobalXlayer => {
                    ("atlas/multistream-requires-global-xlayer", "6.9")
                }
                AtlasSegmentErrorKind::DuplicateInputStreamId => {
                    ("atlas/duplicate-input-stream-id", "6.9.6")
                }
                AtlasSegmentErrorKind::RegionDimensionOutOfRange => {
                    ("atlas/region-dimension-out-of-range", "6.9.3.1")
                }
                AtlasSegmentErrorKind::SegmentCountOutOfRange => {
                    ("atlas/segment-count-out-of-range", "6.9.6")
                }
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
                PaddingErrorKind::AllZeroPayload => "padding/all-zero-payload",
                PaddingErrorKind::InvalidTrailingBits => "padding/invalid-trailing-bits",
            };
            (rule, "5.16", kind.to_string(), *offset, *bit_offset)
        }
        Error::InvalidMetadata {
            offset,
            bit_offset,
            kind,
        } => {
            let (rule, sec) = match kind {
                MetadataErrorKind::UnitPayloadUnderflow => {
                    ("metadata/unit-payload-underflow", "6.16.1")
                }
                MetadataErrorKind::GroupUnitCountTooLarge => {
                    ("metadata/group-unit-count-too-large", "6.16.3")
                }
                MetadataErrorKind::GroupHeaderUnderflow => {
                    ("metadata/group-header-underflow", "6.16.3")
                }
            };
            (rule, sec, kind.to_string(), *offset, *bit_offset)
        }
        _ => return None,
    };
    Some(located(rule_id, section, message, offset, bit_offset))
}

pub(crate) fn payload_parse_error_diagnostic(
    error: &Error,
    spec_section: &'static str,
) -> Diagnostic {
    let mut diagnostic = Diagnostic::error("bitstream/parse-error", error.to_string())
        .with_spec_section(spec_section);
    if let Some(offset) = error.byte_offset() {
        diagnostic = diagnostic.with_byte_offset(offset);
    }
    if let Some(bit_offset) = error.bit_offset() {
        diagnostic = diagnostic.with_bit_offset(bit_offset);
    }
    diagnostic
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn syntax_error_diagnostic_maps_known_error_families() {
        let cases = [
            (
                Error::InvalidTrailingBits {
                    offset: ByteOffset::new(3),
                    bit_offset: BitOffset::from_bits(1),
                    kind: TrailingBitsErrorKind::ZeroBitNotZero,
                },
                "trailing-bits/zero-bit-not-zero",
                "6.2.3",
                3,
                1,
            ),
            (
                Error::InvalidByteAlignment {
                    offset: ByteOffset::new(7),
                    bit_offset: BitOffset::from_bits(5),
                    kind: ByteAlignmentErrorKind::ZeroBitNotZero,
                },
                "byte-alignment/zero-bit-not-zero",
                "6.2.4",
                7,
                5,
            ),
            (
                Error::InvalidObuExtension {
                    offset: ByteOffset::new(9),
                    bit_offset: BitOffset::from_bits(3),
                },
                "obu-header/extension-flag-not-zero",
                "6.2.1",
                9,
                3,
            ),
            (
                Error::InvalidSequenceHeader {
                    offset: ByteOffset::new(4),
                    bit_offset: BitOffset::from_bits(0),
                    kind: SequenceHeaderErrorKind::TimingDisplayTickZero,
                },
                "sequence-header/timing-display-tick-zero",
                "6.4.12",
                4,
                0,
            ),
            (
                Error::InvalidSequenceHeader {
                    offset: ByteOffset::new(4),
                    bit_offset: BitOffset::from_bits(0),
                    kind: SequenceHeaderErrorKind::TimingTimeScaleZero,
                },
                "sequence-header/timing-time-scale-zero",
                "6.4.12",
                4,
                0,
            ),
            (
                Error::InvalidSequenceHeader {
                    offset: ByteOffset::new(4),
                    bit_offset: BitOffset::from_bits(0),
                    kind: SequenceHeaderErrorKind::TimingNumTicksOutOfRange,
                },
                "sequence-header/timing-num-ticks-per-picture-out-of-range",
                "6.4.12",
                4,
                0,
            ),
            (
                Error::InvalidSequenceHeader {
                    offset: ByteOffset::new(11),
                    bit_offset: BitOffset::from_bits(2),
                    kind: SequenceHeaderErrorKind::ChromaFormatOutOfRange,
                },
                "sequence-header/chroma-format-out-of-range",
                "6.4.1",
                11,
                2,
            ),
            (
                Error::InvalidTileParams {
                    offset: ByteOffset::new(13),
                    bit_offset: BitOffset::from_bits(4),
                    kind: TileParamsErrorKind::TileColsOutOfRange,
                },
                "tile-params/tile-cols-out-of-range",
                "6.17.7.2",
                13,
                4,
            ),
            (
                Error::InvalidTileParams {
                    offset: ByteOffset::new(13),
                    bit_offset: BitOffset::from_bits(4),
                    kind: TileParamsErrorKind::TileRowsOutOfRange,
                },
                "tile-params/tile-rows-out-of-range",
                "6.17.7.2",
                13,
                4,
            ),
        ];
        for (error, rule_id, section, byte, bit) in cases {
            let d = syntax_error_diagnostic(&error).unwrap();
            assert_eq!(d.rule_id, rule_id);
            assert_eq!(d.spec_section.as_deref(), Some(section));
            assert_eq!(d.byte_offset, Some(ByteOffset::new(byte)));
            assert_eq!(d.bit_offset, Some(BitOffset::from_bits(bit)));
        }
    }
}
