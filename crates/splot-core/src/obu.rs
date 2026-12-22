// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 OBU header parsing (§ 5.2.2) and stateless OBU payload dispatch (§ 5.2.1).

use crate::bitio::BitReader;
use crate::error::{Error, Result, TrailingBitsErrorKind};
use crate::headers::atlas_segment::{AtlasSegment, parse_atlas_segment_with_reader};
use crate::headers::buffer_removal_timing::{
    BufferRemovalTiming, parse_buffer_removal_timing_with_reader,
};
use crate::headers::content_interpretation::{
    ContentInterpretation, parse_content_interpretation_with_reader,
};
use crate::headers::film_grain::{FilmGrainObu, parse_film_grain_with_reader};
use crate::headers::frame::{FrameHeaderPrefix, parse_frame_header_prefix_with_reader};
use crate::headers::layer_config_record::{
    LayerConfigurationRecord, parse_layer_config_record_with_reader,
};
use crate::headers::metadata::{
    MetadataGroupObu, MetadataShortObu, parse_metadata_group_with_reader,
    parse_metadata_short_with_reader,
};
use crate::headers::operating_point_set::{
    OperatingPointSet, parse_operating_point_set_with_reader,
};
use crate::headers::padding::{PaddingObu, parse_padding_obu_impl};
use crate::headers::quantizer_matrix::{QuantizerMatrixObu, parse_quantizer_matrix_with_reader};
use crate::headers::sequence::{SequenceHeader, parse_sequence_header_with_reader};
use crate::headers::tile_group::{TileGroupHeaderPrefix, parse_tile_group_prefix_with_reader};
use crate::hls::{
    MultiFrameHeader, MultistreamDecoderOperation, parse_msdo_with_reader,
    parse_multi_frame_header_with_reader,
};
use crate::span::ByteOffset;
use crate::syntax::{NoopObserver, SyntaxObserver, SyntaxReader};
use crate::types::{EmbeddedLayerId, ExtendedLayerId, GLOBAL_XLAYER_ID, ObuType, TemporalLayerId};
use serde::{Deserialize, Serialize};
const BLOCKED_ON_ACTIVE_SEQUENCE_HEADER_STATE: &str = "active sequence header state";
pub_enums! {
    /// State-free prefix of a frame-carrying OBU payload (§ 5.18.2 / § 5.19).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[non_exhaustive]
    pub enum FramePayloadPrefix {
        /// Prefix of `tile_group_obu()` (§ 5.19).
        TileGroup(TileGroupHeaderPrefix),
        /// Prefix of a frame header without tile data (§ 5.18.1).
        FrameHeader(FrameHeaderPrefix),
    }
    /// Parsed OBU payload syntax modeled by `splot-core`.
    #[derive(Debug, Clone, PartialEq, Eq)]
    #[non_exhaustive]
    #[expect(missing_docs, reason = "the variants are the OBU types of § 5.2.1")]
    pub enum ParsedObu {
        TemporalDelimiter,
        SequenceHeader(Box<SequenceHeader>),
        Msdo(MultistreamDecoderOperation),
        MultiFrameHeader(Box<MultiFrameHeader>),
        LayerConfigurationRecord(Box<LayerConfigurationRecord>),
        AtlasSegment(Box<AtlasSegment>),
        OperatingPointSet(Box<OperatingPointSet>),
        BufferRemovalTiming(BufferRemovalTiming),
        QuantizationMatrix(Box<QuantizerMatrixObu>),
        FilmGrain(Box<FilmGrainObu>),
        ContentInterpretation(ContentInterpretation),
        Padding(PaddingObu),
        MetadataShort(Box<MetadataShortObu>),
        MetadataGroup(Box<MetadataGroupObu>),
    }
}
pub_structs! {
    /// Parsed AV2 OBU header (AV2 v1.0.0 § 5.2.2).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ObuHeader {
        /// `obu_header_extension_flag`: the second header byte is present.
        pub has_header_extension: bool,
        /// Type from the 5-bit `obu_type` field.
        pub obu_type: ObuType,
        /// `obu_tlayer_id`.
        pub temporal_layer_id: TemporalLayerId,
        /// `obu_mlayer_id`; 0 without the extension.
        pub embedded_layer_id: EmbeddedLayerId,
        /// `obu_xlayer_id`; without the extension, 31 for an MSDO or a temporal delimiter, or 0.
        pub extended_layer_id: ExtendedLayerId,
        /// Length of this header, 1 or 2.
        pub header_size_bytes: u8,
    }
}
/// Payload dispatch status for an OBU whose envelope and header have parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PayloadStatus<'a, T> {
    /// Payload syntax was parsed into a typed representation.
    Parsed(T),
    /// Payload bytes are retained without syntax interpretation.
    Opaque(&'a [u8]),
    /// State-free prefix parsed; remainder requires cross-OBU decoder state.
    PrefixParsed {
        /// Parsed state-free prefix.
        prefix: FramePayloadPrefix,
        /// Reason the remainder was not parsed here.
        blocked_on: &'static str,
        /// Owning feature ID.
        feature: &'static str,
    },
    /// Recognized OBU type without an implemented payload parser.
    Unimplemented {
        /// Owning feature ID.
        feature: &'static str,
        /// Raw payload bytes.
        payload: &'a [u8],
    },
}
/// An OBU payload whose syntax parsed, with the separate result of the payload end (AV2 § 5.2.1).
#[derive(Debug)]
pub struct ObuPayload<'a> {
    /// The typed syntax, which stays available when `tail` is an error.
    pub syntax: PayloadStatus<'a, ParsedObu>,
    /// The extension flag and the trailing bits. `None` when the parser did not reach them.
    pub tail: Option<Result<()>>,
}
impl FramePayloadPrefix {
    /// Stable snake-case label for tools and JSON output.
    pub const fn label(&self) -> &'static str {
        match self {
            Self::TileGroup(_) => "tile_group_prefix",
            Self::FrameHeader(_) => "frame_header_prefix",
        }
    }
    /// The frame header prefix and the number of payload bits before its end.
    ///
    /// `None` for a tile group without a first frame header.
    pub const fn frame_header(&self) -> Option<(&FrameHeaderPrefix, u64)> {
        match self {
            Self::TileGroup(group) => match &group.frame_header {
                Some(header) => Some((header, group.consumed_bits)),
                None => None,
            },
            Self::FrameHeader(header) => Some((header, header.consumed_bits)),
        }
    }
}
impl ParsedObu {
    const fn metadata(&self) -> (&'static str, &'static str) {
        match self {
            Self::TemporalDelimiter => ("AV2-5.5-TEMPORAL-DELIMITER", "temporal_delimiter_obu"),
            Self::SequenceHeader(_) => ("AV2-5.4-SEQUENCE-HEADER", "sequence_header_obu"),
            Self::Msdo(_) => ("AV2-5.6-MSDO", "multistream_decoder_operation_obu"),
            Self::MultiFrameHeader(_) => ("AV2-5.7-MULTI-FRAME-HEADER", "multi_frame_header_obu"),
            Self::LayerConfigurationRecord(_) => {
                ("AV2-5.8-LAYER-CONFIG-RECORD", "layer_config_record_obu")
            }
            Self::AtlasSegment(_) => ("AV2-5.9-ATLAS-SEGMENT", "atlas_segment_info_obu"),
            Self::OperatingPointSet(_) => {
                ("AV2-5.10-OPERATING-POINT-SET", "operating_point_set_obu")
            }
            Self::BufferRemovalTiming(_) => (
                "AV2-5.12-BUFFER-REMOVAL-TIMING",
                "buffer_removal_timing_obu",
            ),
            Self::QuantizationMatrix(_) => ("AV2-5.13-QUANTIZATION-MATRIX", "quantizer_matrix_obu"),
            Self::FilmGrain(_) => ("AV2-5.14-FILM-GRAIN", "film_grain_obu"),
            Self::ContentInterpretation(_) => (
                "AV2-5.15-CONTENT-INTERPRETATION",
                "content_interpretation_obu",
            ),
            Self::Padding(_) => ("AV2-5.16-PADDING", "padding_obu"),
            Self::MetadataShort(_) => ("AV2-5.17.2-METADATA-SHORT", "metadata_short_obu"),
            Self::MetadataGroup(_) => ("AV2-5.17.3-METADATA-GROUP", "metadata_group_obu"),
        }
    }
    /// Implementation-matrix feature ID for this parsed payload syntax.
    pub const fn feature_id(&self) -> &'static str {
        self.metadata().0
    }
    /// Stable snake-case syntax label for tools and JSON output.
    pub const fn syntax_name(&self) -> &'static str {
        self.metadata().1
    }
}
/// Dispatches an OBU payload according to `obu_type` (AV2 § 5.2.1).
///
/// # Errors
/// Returns a typed parser, extension-flag, trailing-bits, or EOF error on malformed input.
pub fn dispatch_obu_payload(
    header: ObuHeader,
    payload: &[u8],
    payload_offset: ByteOffset,
) -> Result<PayloadStatus<'_, ParsedObu>> {
    parse_obu_payload(header, payload, payload_offset, None, &mut NoopObserver)?.complete(payload)
}
/// Dispatches an OBU payload while reporting syntax events to `observer` (AV2 § 5.2.1).
///
/// # Errors
/// Returns any typed parser, extension-flag, trailing-bits, or EOF error.
pub fn dispatch_obu_payload_observed<'a>(
    header: ObuHeader,
    payload: &'a [u8],
    payload_offset: ByteOffset,
    observer: &mut dyn SyntaxObserver,
) -> Result<PayloadStatus<'a, ParsedObu>> {
    parse_obu_payload(header, payload, payload_offset, None, &mut { observer })?.complete(payload)
}
impl<'a> ObuPayload<'a> {
    const fn without_tail(syntax: PayloadStatus<'a, ParsedObu>) -> Self {
        Self { syntax, tail: None }
    }
    fn complete(self, payload: &'a [u8]) -> Result<PayloadStatus<'a, ParsedObu>> {
        self.tail.unwrap_or(Ok(()))?;
        if let PayloadStatus::Parsed(ParsedObu::SequenceHeader(seq)) = &self.syntax
            && let Some(feature) = seq.unimplemented_at
        {
            return Ok(PayloadStatus::Unimplemented { feature, payload });
        }
        Ok(self.syntax)
    }
}
pub(crate) fn parse_obu_payload<'a, O: SyntaxObserver>(
    header: ObuHeader,
    payload: &'a [u8],
    payload_offset: ByteOffset,
    first_picture_in_tu: Option<bool>,
    observer: &mut O,
) -> Result<ObuPayload<'a>> {
    let mut reader = BitReader::new(payload, payload_offset);
    let mut sr = SyntaxReader::new(&mut reader, observer);
    let parsed = match header.obu_type {
        ObuType::Reserved0 | ObuType::Reserved(_) => {
            return Ok(ObuPayload::without_tail(PayloadStatus::Opaque(payload)));
        }
        ObuType::TemporalDelimiter => {
            let bits = (payload.len() as u64).saturating_mul(8);
            let tail = (bits != 0).then(|| parse_trailing_bits_with_reader(&mut sr, bits));
            return Ok(ObuPayload {
                syntax: PayloadStatus::Parsed(ParsedObu::TemporalDelimiter),
                tail,
            });
        }
        ObuType::Padding => {
            let padding = parse_padding_obu_impl(payload, payload_offset, sr.observer_mut())?;
            return Ok(ObuPayload::without_tail(PayloadStatus::Parsed(
                ParsedObu::Padding(padding),
            )));
        }
        t if t.is_tile_group() => {
            let prefix = parse_tile_group_prefix_with_reader(&mut sr, t, first_picture_in_tu)?;
            return Ok(ObuPayload::without_tail(PayloadStatus::PrefixParsed {
                prefix: FramePayloadPrefix::TileGroup(prefix),
                blocked_on: BLOCKED_ON_ACTIVE_SEQUENCE_HEADER_STATE,
                feature: "AV2-5.19-TILE-GROUP",
            }));
        }
        t if t.is_frame_bearing() => {
            let prefix = sr.in_struct("frame_header_info", Some("5.18.2"), |sr| {
                parse_frame_header_prefix_with_reader(sr, t, first_picture_in_tu)
            })?;
            return Ok(ObuPayload::without_tail(PayloadStatus::PrefixParsed {
                prefix: FramePayloadPrefix::FrameHeader(prefix),
                blocked_on: BLOCKED_ON_ACTIVE_SEQUENCE_HEADER_STATE,
                feature: "AV2-5.18-FRAME-HEADER",
            }));
        }
        ObuType::SequenceHeader => {
            let seq = Box::new(parse_sequence_header_with_reader(&mut sr, None)?);
            let modeled = seq.is_fully_parsed();
            let syntax = ParsedObu::SequenceHeader(seq);
            if !modeled {
                return Ok(ObuPayload::without_tail(PayloadStatus::Parsed(syntax)));
            }
            syntax
        }
        ObuType::Msdo => ParsedObu::Msdo(parse_msdo_with_reader(&mut sr)?),
        ObuType::MultiFrameHeader => {
            ParsedObu::MultiFrameHeader(Box::new(parse_multi_frame_header_with_reader(&mut sr)?))
        }
        ObuType::LayerConfigurationRecord => ParsedObu::LayerConfigurationRecord(Box::new(
            parse_layer_config_record_with_reader(&mut sr, header.extended_layer_id)?,
        )),
        ObuType::AtlasSegment => ParsedObu::AtlasSegment(Box::new(
            parse_atlas_segment_with_reader(&mut sr, Some(header.extended_layer_id))?,
        )),
        ObuType::OperatingPointSet => ParsedObu::OperatingPointSet(Box::new(
            parse_operating_point_set_with_reader(&mut sr, header.extended_layer_id)?,
        )),
        ObuType::BufferRemovalTiming => {
            ParsedObu::BufferRemovalTiming(parse_buffer_removal_timing_with_reader(&mut sr)?)
        }
        ObuType::QuantizationMatrix => {
            ParsedObu::QuantizationMatrix(Box::new(parse_quantizer_matrix_with_reader(&mut sr)?))
        }
        ObuType::FilmGrain => {
            ParsedObu::FilmGrain(Box::new(parse_film_grain_with_reader(&mut sr)?))
        }
        ObuType::ContentInterpretation => {
            ParsedObu::ContentInterpretation(parse_content_interpretation_with_reader(&mut sr)?)
        }
        ObuType::MetadataShort => ParsedObu::MetadataShort(Box::new(
            parse_metadata_short_with_reader(&mut sr, payload.len())?,
        )),
        ObuType::MetadataGroup => ParsedObu::MetadataGroup(Box::new(
            parse_metadata_group_with_reader(&mut sr, header.extended_layer_id)?,
        )),
        _ => {
            return Ok(ObuPayload::without_tail(PayloadStatus::Unimplemented {
                feature: "AV2-5.2.1-OBU-DISPATCH",
                payload,
            }));
        }
    };
    let extensible = header.obu_type.is_extensible_obu();
    Ok(ObuPayload {
        syntax: PayloadStatus::Parsed(parsed),
        tail: Some(finish_obu_payload_with_reader(&mut sr, payload, extensible)),
    })
}
noop_parsers! {
    /// Validates extension flag and trailing bits at the OBU boundary (AV2 § 5.2.1).
    finish_obu_payload(payload: &[u8], is_extensible: bool) -> () => finish_obu_payload_with_reader;
    /// Parses AV2 `trailing_bits(nbBits)` from `reader` (AV2 § 5.2.3).
    parse_trailing_bits(nb_bits: u64) -> () => parse_trailing_bits_with_reader;
}
pub(crate) fn finish_obu_payload_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    payload: &[u8],
    is_extensible: bool,
) -> Result<()> {
    if payload.is_empty() {
        return Ok(());
    }
    if is_extensible {
        let pos = sr.pos();
        if sr.read_flag("obu_extension_flag")? {
            return sr.fail_at(pos, Some("obu_extension_flag"), |offset, bit_offset| {
                Error::InvalidObuExtension { offset, bit_offset }
            });
        }
    }
    let remaining = sr.remaining_bits();
    parse_trailing_bits_with_reader(sr, remaining)
}
pub(crate) fn parse_trailing_bits_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    nb_bits: u64,
) -> Result<()> {
    if sr.observer_mut().is_noop() && sr.reader_mut().try_consume_valid_trailing_bits(nb_bits) {
        return Ok(());
    }
    let invalid = |offset, bit_offset, kind| Error::InvalidTrailingBits {
        offset,
        bit_offset,
        kind,
    };
    sr.in_struct("trailing_bits", Some("5.2.3"), |sr| {
        if nb_bits == 0 {
            let pos = sr.pos();
            return sr.fail_at(pos, Some("trailing_one_bit"), |o, b| {
                invalid(o, b, TrailingBitsErrorKind::Empty)
            });
        }
        let pos = sr.pos();
        if sr.read_bit("trailing_one_bit")? != 1 {
            return sr.fail_at(pos, Some("trailing_one_bit"), |o, b| {
                invalid(o, b, TrailingBitsErrorKind::MissingOneBit)
            });
        }
        for _ in 1..nb_bits {
            let pos = sr.pos();
            if sr.read_flag("trailing_zero_bit")? {
                return sr.fail_at(pos, Some("trailing_zero_bit"), |o, b| {
                    invalid(o, b, TrailingBitsErrorKind::ZeroBitNotZero)
                });
            }
        }
        Ok(())
    })
}
/// Parses an AV2 OBU header from `obu_bytes` at offset `start` (AV2 § 5.2.2).
///
/// # Errors
/// Returns [`Error::UnexpectedEof`] if the header is truncated.
pub fn read_obu_header_from_slice(obu_bytes: &[u8], start: ByteOffset) -> Result<ObuHeader> {
    let Some(&b0) = obu_bytes.first() else {
        return Err(Error::UnexpectedEof {
            offset: start,
            needed: 1,
        });
    };
    let has_header_extension = (b0 & 0x80) != 0;
    let obu_type = ObuType::from_raw((b0 >> 2) & 0x1f);
    let temporal_layer_id = TemporalLayerId::from_bits(b0 & 0x03);
    let (embedded_layer_id, extended_layer_id, header_size_bytes) = if has_header_extension {
        let Some(&b1) = obu_bytes.get(1) else {
            return Err(Error::UnexpectedEof {
                offset: start.saturating_add(1),
                needed: 1,
            });
        };
        (
            EmbeddedLayerId::from_bits(b1 >> 5),
            ExtendedLayerId::from_bits(b1 & 0x1f),
            2,
        )
    } else {
        let ext = if obu_type.requires_global_xlayer() {
            GLOBAL_XLAYER_ID
        } else {
            ExtendedLayerId::from_bits(0)
        };
        (EmbeddedLayerId::from_bits(0), ext, 1)
    };
    Ok(ObuHeader {
        has_header_extension,
        obu_type,
        temporal_layer_id,
        embedded_layer_id,
        extended_layer_id,
        header_size_bytes,
    })
}
/// Parses an AV2 OBU header while reporting syntax fields to `observer` (§ 5.2.2).
///
/// # Errors
/// Returns [`Error::UnexpectedEof`] if the header is truncated.
pub fn read_obu_header_from_slice_observed(
    obu_bytes: &[u8],
    start: ByteOffset,
    observer: &mut dyn SyntaxObserver,
) -> Result<ObuHeader> {
    let mut reader = BitReader::new(obu_bytes, start);
    let mut obs = observer;
    let mut sr = SyntaxReader::new(&mut reader, &mut obs);
    sr.in_struct("obu_header", Some("5.2.2"), |sr| {
        let has_header_extension = sr.read_flag("obu_header_extension_flag")?;
        let obu_type = ObuType::from_raw(sr.read_bits_u8("obu_type", 5)?);
        let temporal_layer_id = TemporalLayerId::from_bits(sr.read_bits_u8("obu_tlayer_id", 2)?);
        let (embedded_layer_id, extended_layer_id, header_size_bytes) = if has_header_extension {
            (
                EmbeddedLayerId::from_bits(sr.read_bits_u8("obu_mlayer_id", 3)?),
                ExtendedLayerId::from_bits(sr.read_bits_u8("obu_xlayer_id", 5)?),
                2,
            )
        } else {
            let ext = if obu_type.requires_global_xlayer() {
                GLOBAL_XLAYER_ID
            } else {
                ExtendedLayerId::from_bits(0)
            };
            sr.inferred_u64("obu_mlayer_id", "!obu_header_extension_flag", 0);
            sr.inferred_u64(
                "obu_xlayer_id",
                "!obu_header_extension_flag",
                u64::from(ext.get()),
            );
            (EmbeddedLayerId::from_bits(0), ext, 1)
        };
        Ok(ObuHeader {
            has_header_extension,
            obu_type,
            temporal_layer_id,
            embedded_layer_id,
            extended_layer_id,
            header_size_bytes,
        })
    })
}
/// Parses an AV2 OBU header from `input[start..]` (§ 5.2.2).
///
/// # Errors
/// Returns [`Error::UnexpectedEof`] or [`Error::InvalidObuHeader`] if `start` overflows `usize`.
pub fn read_obu_header(input: &[u8], start: ByteOffset) -> Result<ObuHeader> {
    let idx =
        usize::try_from(start.get()).map_err(|_| Error::InvalidObuHeader { offset: start })?;
    read_obu_header_from_slice(input.get(idx..).unwrap_or(&[]), start)
}
#[cfg(test)]
mod tests {
    use super::*;
    fn dispatch<'a>(hdr: &[u8], payload: &'a [u8]) -> Result<PayloadStatus<'a, ParsedObu>> {
        let header = read_obu_header(hdr, ByteOffset::new(0)).unwrap();
        dispatch_obu_payload(header, payload, ByteOffset::new(hdr.len() as u64))
    }
    #[test]
    fn obu_header_trailing_bits_and_stateless_dispatch() {
        type DispatchCase<'a> = (&'a [u8], Option<ObuType>, &'a [u8], &'a str, &'a str);
        for (bytes, exp) in [
            (&[0x04u8][..], (false, ObuType::SequenceHeader, 0, 0, 0, 1)),
            (&[0x99, 0x65], (true, ObuType::LeadingTileGroup, 1, 3, 5, 2)),
            (
                &[0x08],
                (
                    false,
                    ObuType::TemporalDelimiter,
                    0,
                    0,
                    GLOBAL_XLAYER_ID.get(),
                    1,
                ),
            ),
            (
                &[0x50],
                (false, ObuType::Msdo, 0, 0, GLOBAL_XLAYER_ID.get(), 1),
            ),
        ] {
            let h = read_obu_header(bytes, ByteOffset::new(0)).unwrap();
            assert_eq!(
                (
                    h.has_header_extension,
                    h.obu_type,
                    h.temporal_layer_id.get(),
                    h.embedded_layer_id.get(),
                    h.extended_layer_id.get(),
                    h.header_size_bytes
                ),
                exp
            );
        }
        for eof in [&[0x99u8][..], &[][..]] {
            assert!(matches!(
                read_obu_header(eof, ByteOffset::new(0)),
                Err(Error::UnexpectedEof { .. })
            ));
        }
        let mut r = BitReader::new(&[0b1000_0000], ByteOffset::new(0));
        parse_trailing_bits(&mut r, 8).unwrap();
        assert_eq!(r.remaining_bits(), 0);
        for (bytes, nb, kind) in [
            (&[][..], 0, Some(TrailingBitsErrorKind::Empty)),
            (&[0x00][..], 8, Some(TrailingBitsErrorKind::MissingOneBit)),
            (&[0xC0][..], 8, Some(TrailingBitsErrorKind::ZeroBitNotZero)),
            (&[][..], 1, None),
        ] {
            match (
                parse_trailing_bits(&mut BitReader::new(bytes, ByteOffset::new(0)), nb),
                kind,
            ) {
                (Err(Error::InvalidTrailingBits { kind: g, .. }), Some(e)) => assert_eq!(g, e),
                (Err(Error::UnexpectedEof { .. }), None) => {}
                (other, _) => panic!("unexpected trailing bits result: {other:?}"),
            }
        }
        assert!(matches!(
            dispatch(&[0x08], &[0x80]).unwrap(),
            PayloadStatus::Parsed(ParsedObu::TemporalDelimiter)
        ));
        for p in [[0x40], [0x00]] {
            assert_eq!(dispatch(&[0x00], &p).unwrap(), PayloadStatus::Opaque(&p));
        }
        assert!(matches!(
            dispatch(&[0x08], &[0x00]),
            Err(Error::InvalidTrailingBits {
                kind: TrailingBitsErrorKind::MissingOneBit,
                ..
            })
        ));
        assert!(matches!(
            dispatch(&[0x04], &[0xAB]),
            Err(Error::UnexpectedEof { .. })
        ));
        let cases: &[DispatchCase<'_>] = &[
            (
                &[0x20],
                None,
                &[0x08, 0x04, 0x80],
                "metadata_short_obu",
                "AV2-5.17.2-METADATA-SHORT",
            ),
            (
                &[0x24],
                None,
                &[0x00, 0x00, 0x04, 0x01, 0x80],
                "metadata_group_obu",
                "AV2-5.17.3-METADATA-GROUP",
            ),
            (
                &[0x64],
                Some(ObuType::Padding),
                &[0xDE, 0xAD, 0x80],
                "padding_obu",
                "AV2-5.16-PADDING",
            ),
            (
                &[0xC0, 0x1F],
                Some(ObuType::LayerConfigurationRecord),
                &[0x20, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x40],
                "layer_config_record_obu",
                "AV2-5.8-LAYER-CONFIG-RECORD",
            ),
            (
                &[0xC4, 0x03],
                Some(ObuType::AtlasSegment),
                &[0x0F, 0x20],
                "atlas_segment_info_obu",
                "AV2-5.9-ATLAS-SEGMENT",
            ),
            (
                &[0xC8, 0x1F],
                Some(ObuType::OperatingPointSet),
                &[0x00, 0x40],
                "operating_point_set_obu",
                "AV2-5.10-OPERATING-POINT-SET",
            ),
            (
                &[0x3C],
                Some(ObuType::BufferRemovalTiming),
                &[0x02],
                "buffer_removal_timing_obu",
                "AV2-5.12-BUFFER-REMOVAL-TIMING",
            ),
            (
                &[0x58],
                Some(ObuType::QuantizationMatrix),
                &[0x00, 0x00, 0x80],
                "quantizer_matrix_obu",
                "AV2-5.13-QUANTIZATION-MATRIX",
            ),
            (
                &[0x5C],
                Some(ObuType::FilmGrain),
                &[0x00, 0xC0],
                "film_grain_obu",
                "AV2-5.14-FILM-GRAIN",
            ),
        ];
        for &(hdr, exp_ty, payload, name, fid) in cases {
            let h = read_obu_header(hdr, ByteOffset::new(0)).unwrap();
            if let Some(et) = exp_ty {
                assert_eq!(h.obu_type, et);
            }
            let PayloadStatus::Parsed(parsed) =
                dispatch_obu_payload(h, payload, ByteOffset::new(hdr.len() as u64)).unwrap()
            else {
                panic!("expected parsed payload for {name}");
            };
            assert_eq!((parsed.syntax_name(), parsed.feature_id()), (name, fid));
        }
    }
    #[test]
    fn dispatch_parses_tile_group_prefix_and_blocks_on_state() {
        let h = read_obu_header(&[0x10], ByteOffset::new(0)).unwrap();
        assert_eq!(h.obu_type, ObuType::ClosedLoopKey);
        let PayloadStatus::PrefixParsed {
            prefix: FramePayloadPrefix::TileGroup(tg),
            blocked_on,
            feature,
        } = dispatch_obu_payload(h, &[0xD8], ByteOffset::new(1)).unwrap()
        else {
            panic!("expected tile-group prefix");
        };
        assert_eq!(
            (
                blocked_on,
                feature,
                FramePayloadPrefix::TileGroup(tg).label()
            ),
            (
                "active sequence header state",
                "AV2-5.19-TILE-GROUP",
                "tile_group_prefix"
            )
        );
        let fh = tg
            .frame_header
            .expect("first tile group carries a frame header");
        assert_eq!(
            (
                tg.is_first_tile_group,
                tg.frame_header_present_flag,
                fh.cur_mfh_id.is_zero(),
                fh.seq_header_id_in_frame_header,
                fh.starts_cvs
            ),
            (true, true, true, Some(2), None)
        );
    }
    #[test]
    fn dispatch_parses_bridge_frame_prefix_and_blocks_on_state() {
        let h = read_obu_header(&[0x4C], ByteOffset::new(0)).unwrap();
        assert_eq!(h.obu_type, ObuType::BridgeFrame);
        let PayloadStatus::PrefixParsed {
            prefix: FramePayloadPrefix::FrameHeader(fh),
            blocked_on,
            feature,
        } = dispatch_obu_payload(h, &[0x80], ByteOffset::new(1)).unwrap()
        else {
            panic!("expected bridge frame-header prefix");
        };
        assert_eq!(
            (
                blocked_on,
                feature,
                FramePayloadPrefix::FrameHeader(fh).label()
            ),
            (
                "active sequence header state",
                "AV2-5.18-FRAME-HEADER",
                "frame_header_prefix"
            )
        );
        assert_eq!(
            (
                fh.is_bridge,
                fh.cur_mfh_id.is_zero(),
                fh.seq_header_id_in_frame_header
            ),
            (true, true, Some(0))
        );
    }
    #[test]
    fn dispatch_parses_sef_prefix_and_blocks_on_state() {
        let h = read_obu_header(&[0x30], ByteOffset::new(0)).unwrap();
        assert_eq!(h.obu_type, ObuType::RegularSef);
        let PayloadStatus::PrefixParsed {
            prefix: FramePayloadPrefix::FrameHeader(fh),
            feature,
            ..
        } = dispatch_obu_payload(h, &[0xC0], ByteOffset::new(1)).unwrap()
        else {
            panic!("expected SEF frame-header prefix");
        };
        assert_eq!(
            (
                feature,
                fh.is_bridge,
                fh.is_regular,
                fh.cur_mfh_id.is_zero(),
                fh.starts_cvs
            ),
            ("AV2-5.18-FRAME-HEADER", false, true, true, Some(false))
        );
    }
    #[test]
    fn dispatch_tile_group_eof_in_prefix_is_structured_error() {
        assert!(matches!(
            dispatch(&[0x10], &[]),
            Err(Error::UnexpectedEof { .. })
        ));
    }
    #[test]
    fn dispatch_frame_header_eof_in_prefix_is_structured_error() {
        assert!(matches!(
            dispatch(&[0x30], &[]),
            Err(Error::UnexpectedEof { .. })
        ));
    }
    #[test]
    fn dispatch_covers_every_frame_carrying_type_without_unimplemented() {
        for obu_type in [
            ObuType::ClosedLoopKey,
            ObuType::OpenLoopKey,
            ObuType::LeadingTileGroup,
            ObuType::RegularTileGroup,
            ObuType::Switch,
            ObuType::RasFrame,
            ObuType::LeadingSef,
            ObuType::RegularSef,
            ObuType::LeadingTip,
            ObuType::RegularTip,
            ObuType::BridgeFrame,
        ] {
            let h = read_obu_header(&[obu_type.raw() << 2], ByteOffset::new(0)).unwrap();
            let payload: &[u8] = if obu_type.is_tile_group() {
                &[0x00]
            } else {
                &[0xC0]
            };
            assert!(
                h.obu_type == obu_type
                    && matches!(
                        dispatch_obu_payload(h, payload, ByteOffset::new(1)).unwrap(),
                        PayloadStatus::PrefixParsed { .. }
                    )
            );
        }
    }
}
#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;
    proptest! {
        #[test]
        fn trailing_bits_never_panic(data in proptest::collection::vec(any::<u8>(), 0..64), nb_bits in 0u64..=512) {
            let _ = parse_trailing_bits(&mut BitReader::new(&data, ByteOffset::new(0)), nb_bits);
        }
    }
}
