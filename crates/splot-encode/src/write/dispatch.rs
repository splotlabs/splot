// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The unified complete-OBU payload writer (`ENC-BITSTREAM-WRITER`) — the inverse of [`splot_core::obu::dispatch_obu_payload`] + [`splot_core::obu::finish_obu_payload`].

use crate::write::buffer_removal_timing::write_buffer_removal_timing;
use crate::write::content_interpretation::write_content_interpretation;
use crate::write::guard::{
    WriteError, WriteResult, reject_atlas, reject_brt, reject_ci, reject_fg, reject_lcr,
    reject_meta, reject_mfh, reject_msdo, reject_ops, reject_qm, reject_seq,
};
use crate::write::metadata::{write_metadata_group_obu_flat, write_metadata_short_obu};
use crate::write::multi_frame_header::write_multi_frame_header;
use crate::write::operating_point_set::write_operating_point_set;
use crate::write::quantizer_matrix::write_quantizer_matrix;
use splot_core::headers::padding::PaddingObu;
use splot_core::obu::{ObuHeader, ParsedObu};
use splot_core::types::{ExtendedLayerId, ObuType};
use splot_core::write::BitWriter;
use splot_core::write::atlas_segment::write_atlas_segment;
use splot_core::write::film_grain::write_film_grain;
use splot_core::write::layer_config_record::write_layer_config_record;
use splot_core::write::msdo::write_msdo;
use splot_core::write::obu::write_obu_header;
use splot_core::write::seq_tile::write_sequence_header;

/// Writes one complete OBU — the § 5.2.2 header then the payload + tail — the inverse of a parsed (`ObuHeader`, `ParsedObu`) pair. Equivalent to [`write_obu_header`] followed by [`write_obu_payload`] with `is_extensible` derived from `header.obu_type`. The Annex B size prefix is [`crate::write::write_annexb_obu`]'s job, not this writer's.
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_complete_obu(
    writer: &mut BitWriter,
    header: &ObuHeader,
    payload: &ParsedObu,
    passthrough: &[u8],
) -> WriteResult<()> {
    writer.draft_aligned(|writer| {
        if !obu_type_matches_payload(header.obu_type, payload) {
            return Err(WriteError::ObuTypePayloadMismatch {
                payload: payload.syntax_name(),
            });
        }
        if let ParsedObu::AtlasSegment(atlas) = payload
            && atlas.mode.requires_global_scope()
            && !header.extended_layer_id.is_global()
        {
            return Err(WriteError::NonCanonicalAtlasSegment {
                what: "multistream_requires_global_xlayer",
            });
        }
        write_obu_header(writer, header)?;
        write_obu_payload_inner(
            writer,
            payload,
            header.obu_type.is_extensible_obu(),
            header.extended_layer_id,
            passthrough,
        )
    })
}

/// Writes one OBU payload — the typed body plus the § 5.2.1 / § 6.2.1 OBU tail — the inverse of one [`splot_core::obu::dispatch_obu_payload`] arm followed by [`splot_core::obu::finish_obu_payload`]. The OBU header is [`write_obu_header`] / [`write_complete_obu`]; the Annex B size prefix is [`crate::write::write_annexb_obu`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_obu_payload(
    writer: &mut BitWriter,
    payload: &ParsedObu,
    is_extensible: bool,
    passthrough: &[u8],
) -> WriteResult<()> {
    writer.draft_aligned(|writer| {
        write_obu_payload_inner(
            writer,
            payload,
            is_extensible,
            ExtendedLayerId::from_bits(0),
            passthrough,
        )
    })
}

fn write_obu_payload_inner(
    writer: &mut BitWriter,
    payload: &ParsedObu,
    is_extensible: bool,
    obu_xlayer_id: ExtendedLayerId,
    passthrough: &[u8],
) -> WriteResult<()> {
    match payload {
        ParsedObu::TemporalDelimiter => {
            return reject_meta(!passthrough.is_empty(), "temporal_delimiter_passthrough");
        }
        ParsedObu::SequenceHeader(header) => {
            reject_seq(!passthrough.is_empty(), "sequence_header_passthrough")?;
            write_sequence_header(writer, header)?;
        }
        ParsedObu::Padding(padding) => {
            return write_padding_payload(writer, padding, passthrough);
        }
        ParsedObu::MetadataShort(obu) => {
            write_metadata_short_obu(writer, obu, passthrough)?;
        }
        ParsedObu::MetadataGroup(obu) => {
            write_metadata_group_obu_flat(writer, obu, obu_xlayer_id, passthrough)?;
        }
        ParsedObu::BufferRemovalTiming(brt) => {
            reject_brt(!passthrough.is_empty(), "passthrough")?;
            write_buffer_removal_timing(writer, brt)?;
        }
        ParsedObu::Msdo(msdo) => {
            reject_msdo(!passthrough.is_empty(), "passthrough")?;
            write_msdo(writer, msdo)?;
        }
        ParsedObu::OperatingPointSet(ops) => {
            reject_ops(!passthrough.is_empty(), "passthrough")?;
            write_operating_point_set(writer, ops, obu_xlayer_id)?;
        }
        ParsedObu::ContentInterpretation(ci) => {
            reject_ci(!passthrough.is_empty(), "passthrough")?;
            write_content_interpretation(writer, ci)?;
        }
        ParsedObu::FilmGrain(fg) => {
            reject_fg(!passthrough.is_empty(), "passthrough")?;
            write_film_grain(writer, fg)?;
        }
        ParsedObu::AtlasSegment(atlas) => {
            reject_atlas(!passthrough.is_empty(), "passthrough")?;
            write_atlas_segment(writer, atlas)?;
        }
        ParsedObu::MultiFrameHeader(mfh) => {
            reject_mfh(!passthrough.is_empty(), "passthrough")?;
            write_multi_frame_header(writer, mfh)?;
        }
        ParsedObu::LayerConfigurationRecord(record) => {
            reject_lcr(!passthrough.is_empty(), "passthrough")?;
            write_layer_config_record(writer, record, obu_xlayer_id)?;
        }
        ParsedObu::QuantizationMatrix(qm) => {
            reject_qm(!passthrough.is_empty(), "passthrough")?;
            write_quantizer_matrix(writer, qm)?;
        }
        _ => return Err(WriteError::NonCanonicalMetadata { what: "parsed_obu" }),
    }
    if is_extensible {
        writer.write_bit(0)?;
    }
    writer.write_trailing_bits(8 - writer.bit_len() % 8)
}

fn write_padding_payload(
    scratch: &mut BitWriter,
    padding: &PaddingObu,
    passthrough: &[u8],
) -> WriteResult<()> {
    reject_meta(
        padding.trailing_len == 0 && padding.padding_len != 0,
        "padding_trailing_len",
    )?;
    reject_meta(
        passthrough.len() != padding.padding_len,
        "padding_passthrough_len",
    )?;
    scratch.write_le(passthrough)?;
    if padding.trailing_len > 0 {
        let nb_bits = (padding.trailing_len as u64).saturating_mul(8);
        scratch.write_trailing_bits(nb_bits)?;
    }
    Ok(())
}

fn obu_type_matches_payload(obu_type: ObuType, payload: &ParsedObu) -> bool {
    matches!(
        (obu_type, payload),
        (ObuType::TemporalDelimiter, ParsedObu::TemporalDelimiter)
            | (ObuType::SequenceHeader, ParsedObu::SequenceHeader(_))
            | (ObuType::Msdo, ParsedObu::Msdo(_))
            | (ObuType::MultiFrameHeader, ParsedObu::MultiFrameHeader(_))
            | (
                ObuType::LayerConfigurationRecord,
                ParsedObu::LayerConfigurationRecord(_)
            )
            | (ObuType::AtlasSegment, ParsedObu::AtlasSegment(_))
            | (ObuType::OperatingPointSet, ParsedObu::OperatingPointSet(_))
            | (
                ObuType::BufferRemovalTiming,
                ParsedObu::BufferRemovalTiming(_)
            )
            | (
                ObuType::QuantizationMatrix,
                ParsedObu::QuantizationMatrix(_)
            )
            | (ObuType::FilmGrain, ParsedObu::FilmGrain(_))
            | (
                ObuType::ContentInterpretation,
                ParsedObu::ContentInterpretation(_)
            )
            | (ObuType::Padding, ParsedObu::Padding(_))
            | (ObuType::MetadataShort, ParsedObu::MetadataShort(_))
            | (ObuType::MetadataGroup, ParsedObu::MetadataGroup(_))
    )
}

#[cfg(test)]
#[path = "dispatch_tests.rs"]
mod tests;
