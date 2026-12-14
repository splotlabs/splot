// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Core AV2 bitstream writer primitives (`BitWriter`, OBU framing, and shared HLS header writers).

pub mod atlas_segment;
pub mod bit_writer;
pub mod error;
pub mod film_grain;
pub mod layer_config_record;
pub mod msdo;
pub mod obu;
pub mod segment;
pub mod seq_config;
pub mod seq_header;
pub mod seq_tile;

pub use atlas_segment::write_atlas_segment;
pub use bit_writer::BitWriter;
pub use error::{WriteError, WriteResult};
pub use film_grain::write_film_grain;
pub use layer_config_record::write_layer_config_record;
pub use msdo::write_msdo;
pub use obu::{write_annexb_obu, write_obu_header, write_obu_header_extension};
pub use segment::write_seg_info;
pub use seq_config::{
    write_sequence_inter_config, write_sequence_intra_config, write_sequence_partition_config,
    write_sequence_scc_config, write_sequence_segment_config,
    write_sequence_transform_quant_entropy_config,
};
pub use seq_header::{
    write_cropping_window, write_dependency_maps, write_sequence_decoder_model_info,
    write_sequence_header_general,
};
pub use seq_tile::{
    write_sequence_filter_config, write_sequence_header, write_sequence_tile_config,
};

/// Writes a complete OBU (header + body + trailing bits) for the HLS header variants kept in `splot-core::write`.
///
/// # Errors
/// Returns [`WriteError`] if the OBU header/payload pair is mismatched, unsupported here, or non-canonical.
pub fn write_complete_obu(
    writer: &mut BitWriter,
    header: &crate::obu::ObuHeader,
    payload: &crate::obu::ParsedObu,
    _passthrough: &[u8],
) -> WriteResult<()> {
    use crate::obu::ParsedObu;
    use crate::types::ObuType;
    writer.draft_aligned(|writer| {
        let matches = matches!(
            (header.obu_type, payload),
            (ObuType::SequenceHeader, ParsedObu::SequenceHeader(_))
                | (
                    ObuType::LayerConfigurationRecord,
                    ParsedObu::LayerConfigurationRecord(_)
                )
                | (ObuType::AtlasSegment, ParsedObu::AtlasSegment(_))
                | (ObuType::Msdo, ParsedObu::Msdo(_))
                | (ObuType::FilmGrain, ParsedObu::FilmGrain(_))
        );
        if !matches {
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
        match payload {
            ParsedObu::SequenceHeader(seq) => write_sequence_header(writer, seq)?,
            ParsedObu::LayerConfigurationRecord(rec) => {
                write_layer_config_record(writer, rec, header.extended_layer_id)?;
            }
            ParsedObu::AtlasSegment(seg) => write_atlas_segment(writer, seg)?,
            ParsedObu::Msdo(msdo) => write_msdo(writer, msdo)?,
            ParsedObu::FilmGrain(fg) => write_film_grain(writer, fg)?,
            _ => unreachable!(),
        }
        if header.obu_type.is_extensible_obu() {
            writer.write_bit(0)?;
        }
        writer.write_trailing_bits(8 - writer.bit_len() % 8)
    })
}

#[doc(hidden)]
pub fn write_aggregate_info_fields(
    writer: &mut BitWriter,
    config_idc: u8,
    aggregate_level_idx: u8,
    max_tier_flag: bool,
    max_interop: u8,
) -> WriteResult<()> {
    writer.write_bits_u8(config_idc, 6)?;
    writer.write_bits_u8(aggregate_level_idx, 5)?;
    writer.write_flag(max_tier_flag)?;
    writer.write_bits_u8(max_interop, 4)
}

#[doc(hidden)]
pub fn write_seq_ptl_fields(
    writer: &mut BitWriter,
    profile_idc: u8,
    level_idx: u8,
    tier_flag: bool,
    mlayer_count: u8,
    reserved_2bits: u8,
) -> WriteResult<()> {
    writer.write_bits_u8(profile_idc, 5)?;
    writer.write_bits_u8(level_idx, 5)?;
    writer.write_flag(tier_flag)?;
    writer.write_bits_u8(mlayer_count, 3)?;
    writer.write_bits_u8(reserved_2bits, 2)
}
