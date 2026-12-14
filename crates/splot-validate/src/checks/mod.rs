// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Stateless conformance checks over individual OBUs and single-pass OBU payload parsing shared with [`crate::context`].

mod hls;
mod metadata;
mod sequence;
mod syntax_error;

pub(crate) use syntax_error::{payload_parse_error_diagnostic, syntax_error_diagnostic};

use splot_core::{
    annexb::ObuEnvelope,
    bitio::BitReader,
    error::Error,
    headers::{
        atlas_segment::{AtlasSegment, parse_scoped_atlas_segment},
        buffer_removal_timing::{BufferRemovalTiming, parse_buffer_removal_timing},
        content_interpretation::{ContentInterpretation, parse_content_interpretation},
        film_grain::{FilmGrainObu, parse_film_grain},
        layer_config_record::{LayerConfigurationRecord, parse_layer_config_record},
        metadata::{
            MetadataGroupObu, MetadataShortObu, parse_metadata_group, parse_metadata_short,
        },
        operating_point_set::{OperatingPointSet, parse_operating_point_set},
        padding::parse_padding_obu,
        quantizer_matrix::{QuantizerMatrixObu, parse_quantizer_matrix},
        sequence::{SequenceHeader, parse_sequence_header},
    },
    hls::{MultiFrameHeader, MultistreamDecoderOperation, parse_msdo, parse_multi_frame_header},
    obu::{finish_obu_payload, parse_trailing_bits},
    tile::TileParams,
    types::ObuType,
};

use crate::diagnostic::{ValidationReport, check_err};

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
        let (x, ext) = (
            obu.header.extended_layer_id,
            obu.header.obu_type.is_extensible_obu(),
        );
        let fin = |r: &mut BitReader<'_>| finish_obu_payload(r, obu.payload, ext);
        macro_rules! pmap {
            ($($ty:ident => $res:expr;)* @box $($bty:ident => $bres:expr;)*) => {
                match obu.header.obu_type {
                    ObuType::SequenceHeader => Self::SequenceHeader(parse_sequence_header(&mut r).map(|h| {
                        let tile_params = h.tile.as_ref().and_then(|t| t.params);
                        let tail = h.is_fully_parsed().then(|| fin(&mut r));
                        ParsedSequenceHeader { header: Some(Box::new(h)), tile_params, tail }
                    })),
                    ObuType::Padding => Self::Padding(parse_padding_obu(obu.payload, obu.payload_offset()).map(|_| ())),
                    $(ObuType::$ty => Self::$ty($res.map(|v| (v, fin(&mut r)))),)*
                    $(ObuType::$bty => Self::$bty($bres.map(|v| (Box::new(v), fin(&mut r)))),)*
                    _ => Self::Other,
                }
            };
        }
        pmap! {
            Msdo => parse_msdo(&mut r);
            BufferRemovalTiming => parse_buffer_removal_timing(&mut r);
            ContentInterpretation => parse_content_interpretation(&mut r);
            @box
            MultiFrameHeader => parse_multi_frame_header(&mut r);
            LayerConfigurationRecord => parse_layer_config_record(&mut r, x);
            AtlasSegment => parse_scoped_atlas_segment(&mut r, x);
            OperatingPointSet => parse_operating_point_set(&mut r, x);
            QuantizationMatrix => parse_quantizer_matrix(&mut r);
            FilmGrain => parse_film_grain(&mut r);
            MetadataShort => parse_metadata_short(&mut r, obu.payload.len());
            MetadataGroup => parse_metadata_group(&mut r, x);
        }
    }
}

pub(crate) fn run_obu_checks(
    obu: &ObuEnvelope<'_>,
    parsed: &ParsedObuPayload,
    report: &mut ValidationReport,
) {
    use ParsedObuPayload as P;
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
        check_err!(!obu.payload.is_empty() && obu.payload.iter().all(|&b| b == 0) => report, obu.offset, "obu-reserved/all-zero-payload", "5.3"; "reserved OBU payload is entirely zero; AV2 § 5.3 requires at least one non-zero payload byte (including the trailing bit)");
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
        P::SequenceHeader(r) => sequence::check_sequence_header(obu, r, report),
        P::Msdo(r) => hls::check_msdo(obu, r, report),
        P::MultiFrameHeader(r) => hls::check_multi_frame_header(obu, r, report),
        P::LayerConfigurationRecord(r) => hls::check_layer_config_record(obu, r, report),
        P::AtlasSegment(r) => emit_tail_or_err(r.as_ref().map(|(_, t)| t), "5.9", report),
        P::OperatingPointSet(r) => emit_tail_or_err(r.as_ref().map(|(_, t)| t), "5.10", report),
        P::BufferRemovalTiming(r) => emit_tail_or_err(r.as_ref().map(|(_, t)| t), "5.12", report),
        P::QuantizationMatrix(r) => emit_tail_or_err(r.as_ref().map(|(_, t)| t), "5.13", report),
        P::FilmGrain(r) => emit_tail_or_err(r.as_ref().map(|(_, t)| t), "5.14", report),
        P::ContentInterpretation(r) => hls::check_content_interpretation(obu, r, report),
        P::Padding(Err(e)) => emit_syntax_or_parse_error(e, "5.16", report),
        P::Padding(Ok(())) | P::Other => {}
        P::MetadataShort(r) => metadata::check_metadata_short(obu, r, report),
        P::MetadataGroup(r) => metadata::check_metadata_group(obu, r, report),
    }
    let (is_g, m, t, name, off) = (
        h.extended_layer_id.is_global(),
        h.embedded_layer_id.get(),
        h.temporal_layer_id.get(),
        h.obu_type.spec_name(),
        obu.offset,
    );
    check_err!(h.obu_type.requires_global_xlayer() && !is_g => report, off, "obu-header/global-xlayer-required", "6.2.2"; "{name} requires obu_xlayer_id == GLOBAL_XLAYER_ID (31), found {}", h.extended_layer_id.get());
    check_err!(is_g && (m != 0 || t != 0) => report, off, "obu-header/global-xlayer-requires-base-layers", "6.2.2"; "obu_xlayer_id == GLOBAL_XLAYER_ID requires obu_mlayer_id and obu_tlayer_id == 0 (found mlayer={m}, tlayer={t})");
    check_err!(is_g && !h.obu_type.permits_global_xlayer() => report, off, "obu-header/global-xlayer-allowed-types", "6.2.2"; "{name} is not permitted to use obu_xlayer_id == GLOBAL_XLAYER_ID");
    check_err!(h.obu_type.requires_base_temporal_and_embedded_layer() && (t != 0 || m != 0) => report, off, "obu-header/base-layer-only-types", "6.2.2"; "{name} requires obu_tlayer_id and obu_mlayer_id == 0 (found tlayer={t}, mlayer={m})");
    check_err!(h.obu_type.requires_base_temporal_layer() && t != 0 => report, off, "obu-header/temporal-layer-zero-only-types", "6.2.2"; "{name} requires obu_tlayer_id == 0 (found {t})");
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
    sec: &'static str,
    report: &mut ValidationReport,
) {
    report.push(
        syntax_error_diagnostic(error)
            .unwrap_or_else(|| payload_parse_error_diagnostic(error, sec)),
    );
}

fn emit_tail_or_err(
    res: Result<&Result<(), Error>, &Error>,
    sec: &'static str,
    report: &mut ValidationReport,
) {
    match res {
        Ok(tail) => emit_tail_error(tail, report),
        Err(e) => emit_syntax_or_parse_error(e, sec, report),
    }
}
