// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Maps `splot_core` payload-boundary syntax errors to stable validator diagnostics.

use splot_core::error::{
    AtlasSegmentErrorKind as Atlas, ByteAlignmentErrorKind, Error, LayerConfigRecordErrorKind,
    MetadataErrorKind as Meta, PaddingErrorKind as Pad, SequenceHeaderErrorKind as Seq,
    TileParamsErrorKind as Tile, TrailingBitsErrorKind as Trail,
};

use crate::diagnostic::Diagnostic;

fn with_offsets(mut d: Diagnostic, e: &Error) -> Diagnostic {
    if let Some(off) = e.byte_offset() {
        d = d.with_byte_offset(off);
    }
    if let Some(bit) = e.bit_offset() {
        d = d.with_bit_offset(bit);
    }
    d
}

#[must_use]
pub(crate) fn syntax_error_diagnostic(error: &Error) -> Option<Diagnostic> {
    macro_rules! kmap {
        ($k:expr => $($p:pat => $r:expr, $s:expr;)+) => { (match $k { $($p => ($r, $s),)+ }, $k.to_string()) };
    }
    let ((rule, sec), msg): ((&'static str, &'static str), String) = match error {
        Error::InvalidTrailingBits { kind: k, .. } => kmap!(k =>
            Trail::Empty => "trailing-bits/empty", "6.2.3";
            Trail::MissingOneBit => "trailing-bits/missing-one-bit", "6.2.3";
            Trail::ZeroBitNotZero => "trailing-bits/zero-bit-not-zero", "6.2.3";
        ),
        Error::InvalidByteAlignment { kind: k, .. } => {
            let ByteAlignmentErrorKind::ZeroBitNotZero = k;
            (("byte-alignment/zero-bit-not-zero", "6.2.4"), k.to_string())
        }
        Error::InvalidSequenceHeader { kind: k, .. } => kmap!(k =>
            Seq::SeqHeaderIdOutOfRange => "sequence-header/seq-header-id-out-of-range", "6.4.1";
            Seq::ChromaFormatOutOfRange => "sequence-header/chroma-format-out-of-range", "6.4.1";
            Seq::BitDepthOutOfRange => "sequence-header/bit-depth-out-of-range", "6.4.1";
            Seq::SeqMaxMlayerCountOutOfRange => "sequence-header/seq-max-mlayer-count-out-of-range", "6.4.1";
            Seq::CropLeftOutOfRange => "sequence-header/crop-left-out-of-range", "6.4.1";
            Seq::CropRightOutOfRange => "sequence-header/crop-right-out-of-range", "6.4.1";
            Seq::CropTopOutOfRange => "sequence-header/crop-top-out-of-range", "6.4.1";
            Seq::CropBottomOutOfRange => "sequence-header/crop-bottom-out-of-range", "6.4.1";
            Seq::TimingNumUnitsZero => "sequence-header/timing-num-units-zero", "6.4.1";
            Seq::TimingDisplayTickZero => "sequence-header/timing-display-tick-zero", "6.4.12";
            Seq::TimingTimeScaleZero => "sequence-header/timing-time-scale-zero", "6.4.12";
            Seq::TimingNumTicksOutOfRange => "sequence-header/timing-num-ticks-per-picture-out-of-range", "6.4.12";
        ),
        Error::InvalidTileParams { kind: k, .. } => kmap!(k =>
            Tile::TileColsOutOfRange => "tile-params/tile-cols-out-of-range", "6.17.7.2";
            Tile::TileRowsOutOfRange => "tile-params/tile-rows-out-of-range", "6.17.7.2";
        ),
        Error::InvalidObuExtension { .. } => (
            ("obu-header/extension-flag-not-zero", "6.2.1"),
            "obu_extension_flag must be 0 in this specification version".to_owned(),
        ),
        Error::InvalidLayerConfigRecord { kind: k, .. } => {
            let LayerConfigRecordErrorKind::PayloadSizeOverflow = k;
            (("lcr/payload-size-overflow", "6.8.6"), k.to_string())
        }
        Error::InvalidAtlasSegment { kind: k, .. } => kmap!(k =>
            Atlas::ModeOutOfRange => "atlas/segment-mode-out-of-range", "6.9";
            Atlas::MultistreamRequiresGlobalXlayer => "atlas/multistream-requires-global-xlayer", "6.9";
            Atlas::DuplicateInputStreamId => "atlas/duplicate-input-stream-id", "6.9.6";
            Atlas::RegionDimensionOutOfRange => "atlas/region-dimension-out-of-range", "6.9.3.1";
            Atlas::SegmentCountOutOfRange => "atlas/segment-count-out-of-range", "6.9.6";
        ),
        Error::InvalidQuantizerMatrix { quant_delta, .. } => (
            ("qm/quant-delta-out-of-range", "6.4.11"),
            format!("quant_delta {quant_delta} must be in -128..=127"),
        ),
        Error::InvalidQmIndex {
            qm_index,
            pic_qm_num_minus_1,
            ..
        } => (
            ("frame-header/qm-index-out-of-range", "6.17.2"),
            format!(
                "qm_index {qm_index} must be less than or equal to pic_qm_num_minus_1 ({pic_qm_num_minus_1})"
            ),
        ),
        Error::InvalidPadding { kind: k, .. } => kmap!(k =>
            Pad::AllZeroPayload => "padding/all-zero-payload", "5.16";
            Pad::InvalidTrailingBits => "padding/invalid-trailing-bits", "5.16";
        ),
        Error::InvalidMetadata { kind: k, .. } => kmap!(k =>
            Meta::UnitPayloadUnderflow => "metadata/unit-payload-underflow", "6.16.1";
            Meta::GroupUnitCountTooLarge => "metadata/group-unit-count-too-large", "6.16.3";
            Meta::GroupHeaderUnderflow => "metadata/group-header-underflow", "6.16.3";
        ),
        _ => return None,
    };
    Some(with_offsets(
        Diagnostic::error(rule, msg).with_spec_section(sec),
        error,
    ))
}

pub(crate) fn payload_parse_error_diagnostic(error: &Error, sec: &'static str) -> Diagnostic {
    with_offsets(
        Diagnostic::error("bitstream/parse-error", error.to_string()).with_spec_section(sec),
        error,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use splot_core::span::{BitOffset, ByteOffset};

    #[test]
    fn syntax_error_diagnostic_maps_known_error_families() {
        let (b, bit) = (ByteOffset::new, BitOffset::from_bits);
        macro_rules! chk_map {
            ($($err:expr => $id:expr, $sec:expr, $bo:expr, $bi:expr;)*) => {
                $(
                    let d = syntax_error_diagnostic(&$err).unwrap();
                    assert_eq!((d.rule_id.as_str(), d.spec_section.as_deref(), d.byte_offset, d.bit_offset), ($id, Some($sec), Some(b($bo)), Some(bit($bi))));
                )*
            };
        }
        chk_map! {
            Error::InvalidTrailingBits { offset: b(3), bit_offset: bit(1), kind: Trail::ZeroBitNotZero } => "trailing-bits/zero-bit-not-zero", "6.2.3", 3, 1;
            Error::InvalidByteAlignment { offset: b(7), bit_offset: bit(5), kind: ByteAlignmentErrorKind::ZeroBitNotZero } => "byte-alignment/zero-bit-not-zero", "6.2.4", 7, 5;
            Error::InvalidObuExtension { offset: b(9), bit_offset: bit(3) } => "obu-header/extension-flag-not-zero", "6.2.1", 9, 3;
            Error::InvalidSequenceHeader { offset: b(4), bit_offset: bit(0), kind: Seq::TimingDisplayTickZero } => "sequence-header/timing-display-tick-zero", "6.4.12", 4, 0;
            Error::InvalidSequenceHeader { offset: b(4), bit_offset: bit(0), kind: Seq::TimingTimeScaleZero } => "sequence-header/timing-time-scale-zero", "6.4.12", 4, 0;
            Error::InvalidSequenceHeader { offset: b(4), bit_offset: bit(0), kind: Seq::TimingNumTicksOutOfRange } => "sequence-header/timing-num-ticks-per-picture-out-of-range", "6.4.12", 4, 0;
            Error::InvalidSequenceHeader { offset: b(11), bit_offset: bit(2), kind: Seq::ChromaFormatOutOfRange } => "sequence-header/chroma-format-out-of-range", "6.4.1", 11, 2;
            Error::InvalidTileParams { offset: b(13), bit_offset: bit(4), kind: Tile::TileColsOutOfRange } => "tile-params/tile-cols-out-of-range", "6.17.7.2", 13, 4;
            Error::InvalidTileParams { offset: b(13), bit_offset: bit(4), kind: Tile::TileRowsOutOfRange } => "tile-params/tile-rows-out-of-range", "6.17.7.2", 13, 4;
        }
    }
}
