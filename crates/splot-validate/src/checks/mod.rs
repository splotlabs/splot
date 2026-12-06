// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Stateless conformance checks over individual OBUs and single-pass OBU payload
//! parsing shared with [`crate::context`].

mod hls;
mod metadata;
mod sequence;
mod syntax_error;

pub(crate) use syntax_error::{payload_parse_error_diagnostic, syntax_error_diagnostic};

use splot_core::annexb::ObuEnvelope;
use splot_core::bitio::BitReader;
use splot_core::error::Error;
use splot_core::headers::atlas_segment::{AtlasSegment, parse_scoped_atlas_segment};
use splot_core::headers::buffer_removal_timing::{
    BufferRemovalTiming, parse_buffer_removal_timing,
};
use splot_core::headers::content_interpretation::{
    ContentInterpretation, parse_content_interpretation,
};
use splot_core::headers::film_grain::{FilmGrainObu, parse_film_grain};
use splot_core::headers::layer_config_record::{
    LayerConfigurationRecord, parse_layer_config_record,
};
use splot_core::headers::metadata::{
    MetadataGroupObu, MetadataShortObu, parse_metadata_group, parse_metadata_short,
};
use splot_core::headers::operating_point_set::{OperatingPointSet, parse_operating_point_set};
use splot_core::headers::padding::parse_padding_obu;
use splot_core::headers::quantizer_matrix::{QuantizerMatrixObu, parse_quantizer_matrix};
use splot_core::headers::sequence::{SequenceHeader, parse_sequence_header};
use splot_core::hls::{
    MultiFrameHeader, MultistreamDecoderOperation, parse_msdo, parse_multi_frame_header,
};
use splot_core::obu::{finish_obu_payload, parse_trailing_bits};
use splot_core::tile::TileParams;
use splot_core::types::ObuType;

use crate::diagnostic::{Diagnostic, Severity, ValidationReport};

/// Parsed `sequence_header_obu()` payload, its copied tile params, and its § 5.2.1 tail.
pub(crate) struct ParsedSequenceHeader {
    pub(crate) header: Option<Box<SequenceHeader>>,
    pub(crate) tile_params: Option<TileParams>,
    pub(crate) tail: Option<Result<(), Error>>,
}

/// Parsed non-frame OBU payload plus its § 5.2.1 payload-tail result, computed once
/// per OBU and shared between stateful context observation and stateless syntax checks.
pub(crate) enum ParsedObuPayload {
    SequenceHeader(Result<ParsedSequenceHeader, Error>),
    Msdo(Result<(MultistreamDecoderOperation, Result<(), Error>), Error>),
    MultiFrameHeader(Result<(Box<MultiFrameHeader>, Result<(), Error>), Error>),
    LayerConfigurationRecord(Result<(Box<LayerConfigurationRecord>, Result<(), Error>), Error>),
    AtlasSegment(Result<(Box<AtlasSegment>, Result<(), Error>), Error>),
    OperatingPointSet(Result<(Box<OperatingPointSet>, Result<(), Error>), Error>),
    BufferRemovalTiming(Result<(BufferRemovalTiming, Result<(), Error>), Error>),
    QuantizationMatrix(Result<(Box<QuantizerMatrixObu>, Result<(), Error>), Error>),
    FilmGrain(Result<(Box<FilmGrainObu>, Result<(), Error>), Error>),
    ContentInterpretation(Result<(ContentInterpretation, Result<(), Error>), Error>),
    Padding(Result<(), Error>),
    MetadataShort(Result<(Box<MetadataShortObu>, Result<(), Error>), Error>),
    MetadataGroup(Result<(Box<MetadataGroupObu>, Result<(), Error>), Error>),
    Other,
}

impl ParsedObuPayload {
    /// Parses the payload and § 5.2.1 tail for non-frame OBUs once.
    pub(crate) fn parse(obu: &ObuEnvelope<'_>) -> Self {
        let mut reader = BitReader::new(obu.payload, obu.payload_offset());
        let xlayer = obu.header.extended_layer_id;
        let extensible = obu.header.obu_type.is_extensible_obu();
        match obu.header.obu_type {
            ObuType::SequenceHeader => {
                Self::SequenceHeader(parse_sequence_header(&mut reader).map(|header| {
                    let tile_params = header.tile.as_ref().and_then(|tile| tile.params);
                    let tail = header
                        .is_fully_parsed()
                        .then(|| finish_obu_payload(&mut reader, obu.payload, extensible));
                    ParsedSequenceHeader {
                        header: Some(Box::new(header)),
                        tile_params,
                        tail,
                    }
                }))
            }
            ObuType::Msdo => Self::Msdo(parse_msdo(&mut reader).map(|msdo| {
                let tail = finish_obu_payload(&mut reader, obu.payload, extensible);
                (msdo, tail)
            })),
            ObuType::MultiFrameHeader => {
                Self::MultiFrameHeader(parse_multi_frame_header(&mut reader).map(|mfh| {
                    let tail = finish_obu_payload(&mut reader, obu.payload, extensible);
                    (Box::new(mfh), tail)
                }))
            }
            ObuType::LayerConfigurationRecord => Self::LayerConfigurationRecord(
                parse_layer_config_record(&mut reader, xlayer).map(|record| {
                    let tail = finish_obu_payload(&mut reader, obu.payload, extensible);
                    (Box::new(record), tail)
                }),
            ),
            ObuType::AtlasSegment => Self::AtlasSegment(
                parse_scoped_atlas_segment(&mut reader, xlayer).map(|atlas| {
                    let tail = finish_obu_payload(&mut reader, obu.payload, extensible);
                    (Box::new(atlas), tail)
                }),
            ),
            ObuType::OperatingPointSet => {
                Self::OperatingPointSet(parse_operating_point_set(&mut reader, xlayer).map(|ops| {
                    let tail = finish_obu_payload(&mut reader, obu.payload, extensible);
                    (Box::new(ops), tail)
                }))
            }
            ObuType::BufferRemovalTiming => {
                Self::BufferRemovalTiming(parse_buffer_removal_timing(&mut reader).map(|brt| {
                    let tail = finish_obu_payload(&mut reader, obu.payload, extensible);
                    (brt, tail)
                }))
            }
            ObuType::QuantizationMatrix => {
                Self::QuantizationMatrix(parse_quantizer_matrix(&mut reader).map(|qm| {
                    let tail = finish_obu_payload(&mut reader, obu.payload, extensible);
                    (Box::new(qm), tail)
                }))
            }
            ObuType::FilmGrain => Self::FilmGrain(parse_film_grain(&mut reader).map(|fg| {
                let tail = finish_obu_payload(&mut reader, obu.payload, extensible);
                (Box::new(fg), tail)
            })),
            ObuType::ContentInterpretation => {
                Self::ContentInterpretation(parse_content_interpretation(&mut reader).map(|ci| {
                    let tail = finish_obu_payload(&mut reader, obu.payload, extensible);
                    (ci, tail)
                }))
            }
            ObuType::Padding => {
                Self::Padding(parse_padding_obu(obu.payload, obu.payload_offset()).map(|_| ()))
            }
            ObuType::MetadataShort => Self::MetadataShort(
                parse_metadata_short(&mut reader, obu.payload.len()).map(|metadata| {
                    let tail = finish_obu_payload(&mut reader, obu.payload, extensible);
                    (Box::new(metadata), tail)
                }),
            ),
            ObuType::MetadataGroup => {
                Self::MetadataGroup(parse_metadata_group(&mut reader, xlayer).map(|group| {
                    let tail = finish_obu_payload(&mut reader, obu.payload, extensible);
                    (Box::new(group), tail)
                }))
            }
            _ => Self::Other,
        }
    }
}

/// Runs all stateless per-OBU conformance checks in canonical order using the
/// already-parsed payload.
pub(crate) fn run_obu_checks(
    obu: &ObuEnvelope<'_>,
    parsed: &ParsedObuPayload,
    report: &mut ValidationReport,
) {
    let header = &obu.header;
    if header.obu_type.is_reserved() {
        report.push(
            Diagnostic::new(
                Severity::Info,
                "obu-header/reserved-obu-type",
                format!(
                    "reserved obu_type {} is ignored by conformant decoders",
                    header.obu_type.raw()
                ),
            )
            .with_spec_section("6.2.2")
            .with_byte_offset(obu.offset),
        );
        if !obu.payload.is_empty() && obu.payload.iter().all(|&byte| byte == 0) {
            report.push(
                Diagnostic::error(
                    "obu-reserved/all-zero-payload",
                    "reserved OBU payload is entirely zero; AV2 § 5.3 requires at least one \
                     non-zero payload byte (including the trailing bit)",
                )
                .with_spec_section("5.3")
                .with_byte_offset(obu.offset),
            );
        }
    }

    if header.obu_type == ObuType::TemporalDelimiter && !obu.payload.is_empty() {
        let mut reader = BitReader::new(obu.payload, obu.payload_offset());
        let nb_bits = (obu.payload.len() as u64).saturating_mul(8);
        if let Err(error) = parse_trailing_bits(&mut reader, nb_bits)
            && let Some(diagnostic) = syntax_error_diagnostic(&error)
        {
            report.push(diagnostic);
        }
    }

    match parsed {
        ParsedObuPayload::SequenceHeader(result) => {
            sequence::check_sequence_header(obu, result, report);
        }
        ParsedObuPayload::Msdo(result) => hls::check_msdo(obu, result, report),
        ParsedObuPayload::MultiFrameHeader(result) => {
            hls::check_multi_frame_header(obu, result, report);
        }
        ParsedObuPayload::LayerConfigurationRecord(result) => {
            hls::check_layer_config_record(obu, result, report);
        }
        ParsedObuPayload::AtlasSegment(result) => {
            emit_parsed_tail_or_error(result.as_ref().map(|(_, tail)| tail), "5.9", report);
        }
        ParsedObuPayload::OperatingPointSet(result) => {
            emit_parsed_tail_or_error(result.as_ref().map(|(_, tail)| tail), "5.10", report);
        }
        ParsedObuPayload::BufferRemovalTiming(result) => {
            emit_parsed_tail_or_error(result.as_ref().map(|(_, tail)| tail), "5.12", report);
        }
        ParsedObuPayload::QuantizationMatrix(result) => {
            emit_parsed_tail_or_error(result.as_ref().map(|(_, tail)| tail), "5.13", report);
        }
        ParsedObuPayload::FilmGrain(result) => {
            emit_parsed_tail_or_error(result.as_ref().map(|(_, tail)| tail), "5.14", report);
        }
        ParsedObuPayload::ContentInterpretation(result) => {
            hls::check_content_interpretation(obu, result, report);
        }
        ParsedObuPayload::Padding(Err(error)) => {
            report.push(
                syntax_error_diagnostic(error)
                    .unwrap_or_else(|| payload_parse_error_diagnostic(error, "5.16")),
            );
        }
        ParsedObuPayload::Padding(Ok(())) | ParsedObuPayload::Other => {}
        ParsedObuPayload::MetadataShort(result) => {
            metadata::check_metadata_short(obu, result, report);
        }
        ParsedObuPayload::MetadataGroup(result) => {
            metadata::check_metadata_group(obu, result, report);
        }
    }

    check_obu_header_layers(obu, report);
}

/// Emits a § 5.2.1 payload-tail diagnostic when `tail` is an error.
pub(super) fn emit_tail_error(tail: &Result<(), Error>, report: &mut ValidationReport) {
    if let Err(error) = tail
        && let Some(diagnostic) = syntax_error_diagnostic(error)
    {
        report.push(diagnostic);
    }
}

/// Emits either the payload-tail error or a parse error for OBUs with no extra stateless
/// payload checks.
fn emit_parsed_tail_or_error(
    result: Result<&Result<(), Error>, &Error>,
    spec_section: &'static str,
    report: &mut ValidationReport,
) {
    match result {
        Ok(tail) => emit_tail_error(tail, report),
        Err(error) => report.push(
            syntax_error_diagnostic(error)
                .unwrap_or_else(|| payload_parse_error_diagnostic(error, spec_section)),
        ),
    }
}

/// Runs the five § 6.2.2 OBU-header layer-id checks in canonical order.
fn check_obu_header_layers(obu: &ObuEnvelope<'_>, report: &mut ValidationReport) {
    let header = &obu.header;
    let is_global = header.extended_layer_id.is_global();
    let mlayer = header.embedded_layer_id.get();
    let tlayer = header.temporal_layer_id.get();

    if header.obu_type.requires_global_xlayer() && !is_global {
        report.push(
            Diagnostic::error(
                "obu-header/global-xlayer-required",
                format!(
                    "{} requires obu_xlayer_id == GLOBAL_XLAYER_ID (31), found {}",
                    header.obu_type.spec_name(),
                    header.extended_layer_id.get()
                ),
            )
            .with_spec_section("6.2.2")
            .with_byte_offset(obu.offset),
        );
    }

    if is_global && (mlayer != 0 || tlayer != 0) {
        report.push(
            Diagnostic::error(
                "obu-header/global-xlayer-requires-base-layers",
                format!(
                    "obu_xlayer_id == GLOBAL_XLAYER_ID requires obu_mlayer_id and obu_tlayer_id == 0 \
                     (found mlayer={mlayer}, tlayer={tlayer})"
                ),
            )
            .with_spec_section("6.2.2")
            .with_byte_offset(obu.offset),
        );
    }

    if is_global && !header.obu_type.permits_global_xlayer() {
        report.push(
            Diagnostic::error(
                "obu-header/global-xlayer-allowed-types",
                format!(
                    "{} is not permitted to use obu_xlayer_id == GLOBAL_XLAYER_ID",
                    header.obu_type.spec_name()
                ),
            )
            .with_spec_section("6.2.2")
            .with_byte_offset(obu.offset),
        );
    }

    if header.obu_type.requires_base_temporal_and_embedded_layer() && (tlayer != 0 || mlayer != 0) {
        report.push(
            Diagnostic::error(
                "obu-header/base-layer-only-types",
                format!(
                    "{} requires obu_tlayer_id and obu_mlayer_id == 0 (found tlayer={tlayer}, mlayer={mlayer})",
                    header.obu_type.spec_name(),
                ),
            )
            .with_spec_section("6.2.2")
            .with_byte_offset(obu.offset),
        );
    }

    if header.obu_type.requires_base_temporal_layer() && tlayer != 0 {
        report.push(
            Diagnostic::error(
                "obu-header/temporal-layer-zero-only-types",
                format!(
                    "{} requires obu_tlayer_id == 0 (found {tlayer})",
                    header.obu_type.spec_name(),
                ),
            )
            .with_spec_section("6.2.2")
            .with_byte_offset(obu.offset),
        );
    }
}
