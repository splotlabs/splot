// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Stateless conformance checks over individual OBUs and single-pass OBU payload parsing shared with [`crate::context`].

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

use crate::diagnostic::{ValidationReport, emit_err};

pub(crate) struct ParsedSequenceHeader {
    pub(crate) header: Option<Box<SequenceHeader>>,
    pub(crate) tile_params: Option<TileParams>,
    pub(crate) tail: Option<Result<(), Error>>,
}

type TailResult<T> = Result<(T, Result<(), Error>), Error>;

pub(crate) enum ParsedObuPayload {
    SequenceHeader(Result<ParsedSequenceHeader, Error>),
    Msdo(TailResult<MultistreamDecoderOperation>),
    MultiFrameHeader(TailResult<Box<MultiFrameHeader>>),
    LayerConfigurationRecord(TailResult<Box<LayerConfigurationRecord>>),
    AtlasSegment(TailResult<Box<AtlasSegment>>),
    OperatingPointSet(TailResult<Box<OperatingPointSet>>),
    BufferRemovalTiming(TailResult<BufferRemovalTiming>),
    QuantizationMatrix(TailResult<Box<QuantizerMatrixObu>>),
    FilmGrain(TailResult<Box<FilmGrainObu>>),
    ContentInterpretation(TailResult<ContentInterpretation>),
    Padding(Result<(), Error>),
    MetadataShort(TailResult<Box<MetadataShortObu>>),
    MetadataGroup(TailResult<Box<MetadataGroupObu>>),
    Other,
}

impl ParsedObuPayload {
    pub(crate) fn parse(obu: &ObuEnvelope<'_>) -> Self {
        let mut r = BitReader::new(obu.payload, obu.payload_offset());
        let x = obu.header.extended_layer_id;
        let ext = obu.header.obu_type.is_extensible_obu();
        let fin = |r: &mut BitReader<'_>| finish_obu_payload(r, obu.payload, ext);
        macro_rules! boxed {
            ($var:ident, $res:expr) => {
                Self::$var($res.map(|v| (Box::new(v), fin(&mut r))))
            };
        }
        match obu.header.obu_type {
            ObuType::SequenceHeader => {
                Self::SequenceHeader(parse_sequence_header(&mut r).map(|h| {
                    let tile_params = h.tile.as_ref().and_then(|t| t.params);
                    let tail = h.is_fully_parsed().then(|| fin(&mut r));
                    ParsedSequenceHeader {
                        header: Some(Box::new(h)),
                        tile_params,
                        tail,
                    }
                }))
            }
            ObuType::Msdo => Self::Msdo(parse_msdo(&mut r).map(|v| (v, fin(&mut r)))),
            ObuType::MultiFrameHeader => boxed!(MultiFrameHeader, parse_multi_frame_header(&mut r)),
            ObuType::LayerConfigurationRecord => boxed!(
                LayerConfigurationRecord,
                parse_layer_config_record(&mut r, x)
            ),
            ObuType::AtlasSegment => boxed!(AtlasSegment, parse_scoped_atlas_segment(&mut r, x)),
            ObuType::OperatingPointSet => {
                boxed!(OperatingPointSet, parse_operating_point_set(&mut r, x))
            }
            ObuType::BufferRemovalTiming => Self::BufferRemovalTiming(
                parse_buffer_removal_timing(&mut r).map(|v| (v, fin(&mut r))),
            ),
            ObuType::QuantizationMatrix => {
                boxed!(QuantizationMatrix, parse_quantizer_matrix(&mut r))
            }
            ObuType::FilmGrain => boxed!(FilmGrain, parse_film_grain(&mut r)),
            ObuType::ContentInterpretation => Self::ContentInterpretation(
                parse_content_interpretation(&mut r).map(|v| (v, fin(&mut r))),
            ),
            ObuType::Padding => {
                Self::Padding(parse_padding_obu(obu.payload, obu.payload_offset()).map(|_| ()))
            }
            ObuType::MetadataShort => boxed!(
                MetadataShort,
                parse_metadata_short(&mut r, obu.payload.len())
            ),
            ObuType::MetadataGroup => boxed!(MetadataGroup, parse_metadata_group(&mut r, x)),
            _ => Self::Other,
        }
    }
}

pub(crate) fn run_obu_checks(
    obu: &ObuEnvelope<'_>,
    parsed: &ParsedObuPayload,
    report: &mut ValidationReport,
) {
    let h = &obu.header;
    if h.obu_type.is_reserved() {
        report.info(
            "obu-header/reserved-obu-type",
            "6.2.2",
            obu.offset,
            format!(
                "reserved obu_type {} is ignored by conformant decoders",
                h.obu_type.raw()
            ),
        );
        if !obu.payload.is_empty() && obu.payload.iter().all(|&b| b == 0) {
            emit_err!(report, obu.offset, "obu-reserved/all-zero-payload", "5.3"; "reserved OBU payload is entirely zero; AV2 § 5.3 requires at least one non-zero payload byte (including the trailing bit)");
        }
    }
    if h.obu_type == ObuType::TemporalDelimiter && !obu.payload.is_empty() {
        let mut r = BitReader::new(obu.payload, obu.payload_offset());
        if let Err(err) = parse_trailing_bits(&mut r, (obu.payload.len() as u64).saturating_mul(8))
            && let Some(d) = syntax_error_diagnostic(&err)
        {
            report.push(d);
        }
    }
    match parsed {
        ParsedObuPayload::SequenceHeader(r) => sequence::check_sequence_header(obu, r, report),
        ParsedObuPayload::Msdo(r) => hls::check_msdo(obu, r, report),
        ParsedObuPayload::MultiFrameHeader(r) => hls::check_multi_frame_header(obu, r, report),
        ParsedObuPayload::LayerConfigurationRecord(r) => {
            hls::check_layer_config_record(obu, r, report);
        }
        ParsedObuPayload::AtlasSegment(r) => {
            emit_parsed_tail_or_error(r.as_ref().map(|(_, t)| t), "5.9", report);
        }
        ParsedObuPayload::OperatingPointSet(r) => {
            emit_parsed_tail_or_error(r.as_ref().map(|(_, t)| t), "5.10", report);
        }
        ParsedObuPayload::BufferRemovalTiming(r) => {
            emit_parsed_tail_or_error(r.as_ref().map(|(_, t)| t), "5.12", report);
        }
        ParsedObuPayload::QuantizationMatrix(r) => {
            emit_parsed_tail_or_error(r.as_ref().map(|(_, t)| t), "5.13", report);
        }
        ParsedObuPayload::FilmGrain(r) => {
            emit_parsed_tail_or_error(r.as_ref().map(|(_, t)| t), "5.14", report);
        }
        ParsedObuPayload::ContentInterpretation(r) => {
            hls::check_content_interpretation(obu, r, report);
        }
        ParsedObuPayload::Padding(Err(e)) => emit_syntax_or_parse_error(e, "5.16", report),
        ParsedObuPayload::Padding(Ok(())) | ParsedObuPayload::Other => {}
        ParsedObuPayload::MetadataShort(r) => metadata::check_metadata_short(obu, r, report),
        ParsedObuPayload::MetadataGroup(r) => metadata::check_metadata_group(obu, r, report),
    }
    check_obu_header_layers(obu, report);
}

pub(super) fn emit_tail_error(tail: &Result<(), Error>, report: &mut ValidationReport) {
    if let Err(err) = tail
        && let Some(d) = syntax_error_diagnostic(err)
    {
        report.push(d);
    }
}

pub(super) fn emit_syntax_or_parse_error(
    error: &Error,
    spec_section: &'static str,
    report: &mut ValidationReport,
) {
    report.push(
        syntax_error_diagnostic(error)
            .unwrap_or_else(|| payload_parse_error_diagnostic(error, spec_section)),
    );
}

fn emit_parsed_tail_or_error(
    result: Result<&Result<(), Error>, &Error>,
    spec_section: &'static str,
    report: &mut ValidationReport,
) {
    match result {
        Ok(tail) => emit_tail_error(tail, report),
        Err(error) => emit_syntax_or_parse_error(error, spec_section, report),
    }
}

fn check_obu_header_layers(obu: &ObuEnvelope<'_>, report: &mut ValidationReport) {
    let h = &obu.header;
    let is_global = h.extended_layer_id.is_global();
    let (m, t, name) = (
        h.embedded_layer_id.get(),
        h.temporal_layer_id.get(),
        h.obu_type.spec_name(),
    );
    let off = obu.offset;
    if h.obu_type.requires_global_xlayer() && !is_global {
        emit_err!(report, off, "obu-header/global-xlayer-required", "6.2.2"; "{name} requires obu_xlayer_id == GLOBAL_XLAYER_ID (31), found {}", h.extended_layer_id.get());
    }
    if is_global && (m != 0 || t != 0) {
        emit_err!(report, off, "obu-header/global-xlayer-requires-base-layers", "6.2.2"; "obu_xlayer_id == GLOBAL_XLAYER_ID requires obu_mlayer_id and obu_tlayer_id == 0 (found mlayer={m}, tlayer={t})");
    }
    if is_global && !h.obu_type.permits_global_xlayer() {
        emit_err!(report, off, "obu-header/global-xlayer-allowed-types", "6.2.2"; "{name} is not permitted to use obu_xlayer_id == GLOBAL_XLAYER_ID");
    }
    if h.obu_type.requires_base_temporal_and_embedded_layer() && (t != 0 || m != 0) {
        emit_err!(report, off, "obu-header/base-layer-only-types", "6.2.2"; "{name} requires obu_tlayer_id and obu_mlayer_id == 0 (found tlayer={t}, mlayer={m})");
    }
    if h.obu_type.requires_base_temporal_layer() && t != 0 {
        emit_err!(report, off, "obu-header/temporal-layer-zero-only-types", "6.2.2"; "{name} requires obu_tlayer_id == 0 (found {t})");
    }
}
