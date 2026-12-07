// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The unified complete-OBU payload writer (`ENC-BITSTREAM-WRITER`) — the inverse of
//! [`crate::obu::dispatch_obu_payload`] + [`crate::obu::finish_obu_payload`].

use crate::headers::padding::PaddingObu;
use crate::obu::{ObuHeader, ParsedObu};
use crate::types::{ExtendedLayerId, ObuType};
use crate::write::atlas_segment::write_atlas_segment;
use crate::write::bit_writer::BitWriter;
use crate::write::buffer_removal_timing::write_buffer_removal_timing;
use crate::write::content_interpretation::write_content_interpretation;
use crate::write::error::{WriteError, WriteResult};
use crate::write::film_grain::write_film_grain;
use crate::write::layer_config_record::write_layer_config_record;
use crate::write::metadata::{write_metadata_group_obu_flat, write_metadata_short_obu};
use crate::write::msdo::write_msdo;
use crate::write::multi_frame_header::write_multi_frame_header;
use crate::write::obu::write_obu_header;
use crate::write::operating_point_set::write_operating_point_set;
use crate::write::quantizer_matrix::write_quantizer_matrix;
use crate::write::seq_tile::write_sequence_header;

/// Writes one complete OBU — the § 5.2.2 header then the payload + tail — the inverse of a
/// parsed (`ObuHeader`, `ParsedObu`) pair. Equivalent to [`write_obu_header`] followed by
/// [`write_obu_payload`] with `is_extensible` derived from `header.obu_type`. The Annex B
/// size prefix is [`crate::write::write_annexb_obu`]'s job, not this writer's.
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_complete_obu(
    writer: &mut BitWriter,
    header: &ObuHeader,
    payload: &ParsedObu,
    passthrough: &[u8],
) -> WriteResult<()> {
    if !writer.is_byte_aligned() {
        return Err(WriteError::WriterNotByteAligned);
    }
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
    let mut scratch = BitWriter::new();
    write_obu_header(&mut scratch, header)?;
    write_obu_payload_inner(
        &mut scratch,
        payload,
        header.obu_type.is_extensible_obu(),
        header.extended_layer_id,
        passthrough,
    )?;
    writer.append(&scratch)
}

/// Writes one OBU payload — the typed body plus the § 5.2.1 / § 6.2.1 OBU tail — the inverse
/// of one [`crate::obu::dispatch_obu_payload`] arm followed by
/// [`crate::obu::finish_obu_payload`]. The OBU header is [`write_obu_header`] /
/// [`write_complete_obu`]; the Annex B size prefix is [`crate::write::write_annexb_obu`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_obu_payload(
    writer: &mut BitWriter,
    payload: &ParsedObu,
    is_extensible: bool,
    passthrough: &[u8],
) -> WriteResult<()> {
    write_obu_payload_inner(
        writer,
        payload,
        is_extensible,
        ExtendedLayerId::from_bits(0),
        passthrough,
    )
}

fn write_obu_payload_inner(
    writer: &mut BitWriter,
    payload: &ParsedObu,
    is_extensible: bool,
    obu_xlayer_id: ExtendedLayerId,
    passthrough: &[u8],
) -> WriteResult<()> {
    if !writer.is_byte_aligned() {
        return Err(WriteError::WriterNotByteAligned);
    }

    let mut scratch = BitWriter::new();
    match payload {
        ParsedObu::TemporalDelimiter => {
            if !passthrough.is_empty() {
                return Err(WriteError::NonCanonicalMetadata {
                    what: "temporal_delimiter_passthrough",
                });
            }
        }
        ParsedObu::SequenceHeader(header) => {
            if !passthrough.is_empty() {
                return Err(WriteError::NonCanonicalSequenceValue {
                    what: "sequence_header_passthrough",
                });
            }
            write_sequence_header(&mut scratch, header)?;
            write_generic_tail(&mut scratch, is_extensible)?;
        }
        ParsedObu::Padding(padding) => {
            write_padding_payload(&mut scratch, padding, passthrough)?;
        }
        ParsedObu::MetadataShort(obu) => {
            write_metadata_short_obu(&mut scratch, obu, passthrough)?;
            write_generic_tail(&mut scratch, is_extensible)?;
        }
        ParsedObu::MetadataGroup(obu) => {
            write_metadata_group_obu_flat(&mut scratch, obu, obu_xlayer_id, passthrough)?;
            write_generic_tail(&mut scratch, is_extensible)?;
        }
        ParsedObu::BufferRemovalTiming(brt) => {
            if !passthrough.is_empty() {
                return Err(WriteError::NonCanonicalBufferRemovalTiming {
                    what: "passthrough",
                });
            }
            write_buffer_removal_timing(&mut scratch, brt)?;
            write_generic_tail(&mut scratch, is_extensible)?;
        }
        ParsedObu::Msdo(msdo) => {
            if !passthrough.is_empty() {
                return Err(WriteError::NonCanonicalMsdo {
                    what: "passthrough",
                });
            }
            write_msdo(&mut scratch, msdo)?;
            write_generic_tail(&mut scratch, is_extensible)?;
        }
        ParsedObu::OperatingPointSet(ops) => {
            if !passthrough.is_empty() {
                return Err(WriteError::NonCanonicalOperatingPointSet {
                    what: "passthrough",
                });
            }
            write_operating_point_set(&mut scratch, ops, obu_xlayer_id)?;
            write_generic_tail(&mut scratch, is_extensible)?;
        }
        ParsedObu::ContentInterpretation(ci) => {
            if !passthrough.is_empty() {
                return Err(WriteError::NonCanonicalContentInterpretation {
                    what: "passthrough",
                });
            }
            write_content_interpretation(&mut scratch, ci)?;
            write_generic_tail(&mut scratch, is_extensible)?;
        }
        ParsedObu::FilmGrain(fg) => {
            if !passthrough.is_empty() {
                return Err(WriteError::NonCanonicalFilmGrain {
                    what: "passthrough",
                });
            }
            write_film_grain(&mut scratch, fg)?;
            write_generic_tail(&mut scratch, is_extensible)?;
        }
        ParsedObu::AtlasSegment(atlas) => {
            if !passthrough.is_empty() {
                return Err(WriteError::NonCanonicalAtlasSegment {
                    what: "passthrough",
                });
            }
            write_atlas_segment(&mut scratch, atlas)?;
            write_generic_tail(&mut scratch, is_extensible)?;
        }
        ParsedObu::MultiFrameHeader(mfh) => {
            if !passthrough.is_empty() {
                return Err(WriteError::NonCanonicalMultiFrameHeader {
                    what: "passthrough",
                });
            }
            write_multi_frame_header(&mut scratch, mfh)?;
            write_generic_tail(&mut scratch, is_extensible)?;
        }
        ParsedObu::LayerConfigurationRecord(record) => {
            if !passthrough.is_empty() {
                return Err(WriteError::NonCanonicalLayerConfigRecord {
                    what: "passthrough",
                });
            }
            write_layer_config_record(&mut scratch, record, obu_xlayer_id)?;
            write_generic_tail(&mut scratch, is_extensible)?;
        }
        ParsedObu::QuantizationMatrix(qm) => {
            if !passthrough.is_empty() {
                return Err(WriteError::NonCanonicalQuantizationMatrix {
                    what: "passthrough",
                });
            }
            write_quantizer_matrix(&mut scratch, qm)?;
            write_generic_tail(&mut scratch, is_extensible)?;
        }
    }
    writer.append(&scratch)
}

fn write_generic_tail(scratch: &mut BitWriter, is_extensible: bool) -> WriteResult<()> {
    if is_extensible {
        scratch.write_bit(0)?;
    }
    let nb_bits = bits_to_byte_boundary(scratch.bit_len());
    scratch.write_trailing_bits(nb_bits)
}

fn bits_to_byte_boundary(bit_len: u64) -> u64 {
    let rem = bit_len % 8;
    if rem == 0 { 8 } else { 8 - rem }
}

fn write_padding_payload(
    scratch: &mut BitWriter,
    padding: &PaddingObu,
    passthrough: &[u8],
) -> WriteResult<()> {
    if padding.trailing_len == 0 && padding.padding_len != 0 {
        return Err(WriteError::NonCanonicalMetadata {
            what: "padding_trailing_len",
        });
    }
    if passthrough.len() != padding.padding_len {
        return Err(WriteError::NonCanonicalMetadata {
            what: "padding_passthrough_len",
        });
    }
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
include!("dispatch_tests.rs");
