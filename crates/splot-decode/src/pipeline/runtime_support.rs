// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::headers::frame::FrameSize;
use splot_core::headers::sequence::ChromaFormatIdc;
use splot_core::span::ByteOffset;
use splot_recon::BitDepth;

use crate::DecodeLimitName;
use crate::bitstream::stream_plan::DecodeSourceIssue;
use crate::bitstream::tile_payload::{
    FrameCandidateTileBoundaryError as TileErr, FrameCandidateTileMalformed as TileMal,
    FrameCandidateTileUnsupportedReason,
};
use crate::error::{DecodeError, DecodeUnsupportedFeature, Result};
use crate::support::pipeline_limits::decoded_frame_storage_budget;

use super::bytes_per_sample;

const SPEC_SECTION: &str = "7.1";

def_fns! {
    pub(super) fn decode_tile_boundary_error(error: TileErr, offset: ByteOffset) -> DecodeError => match error {
        TileErr::Limit(source) => DecodeError::Limit { source },
        TileErr::Malformed(mal) => unsupported(match mal {
            TileMal::CandidateEnvelopeMismatch { field } => field.reason(),
            TileMal::ObuSizeSmallerThanHeader { .. } => "obu_size_smaller_than_header",
            TileMal::SourceRangeOutOfBounds { .. } => "source_range_out_of_bounds",
            TileMal::TileGroupStructureIncomplete => "tile_group_structure_incomplete",
            TileMal::TileGroupStructureInvalid => "tile_group_structure_invalid",
            TileMal::TileGroupPayloadRangeInvalid => "tile_group_payload_range_invalid",
            TileMal::TileGroupRangeInvalid { .. } => "tile_group_range_invalid",
            TileMal::TileGroupPositionMismatch { .. } => "tile_group_position_mismatch",
        }, None, "decode runtime could not derive a source-backed tile payload boundary"),
        TileErr::MissingFact { .. } => unsupported("missing_tile_fact", None, "decode runtime requires complete parser-derived tile facts"),
        TileErr::Unsupported { reason: FrameCandidateTileUnsupportedReason::BackwardReferenceUpdate } =>
            unsupported_with_spec("backward_reference_update", Some(offset), "decode runtime requires active use_bru == 1 frames with bru_inactive == 0", "5.20.2.1"),
        TileErr::Unsupported { .. } | TileErr::Boundary(_) => unsupported("unsupported_tile_boundary", None, "decode runtime requires source-backed tile work units"),
    };

    pub(crate) fn ensure_runtime_limits(limits: crate::DecodeLimits, width: u32, height: u32, tile_payload_bytes: u64, bit_depth: BitDepth, chroma_format: ChromaFormatIdc) -> Result<()> => {
        limits.ensure(DecodeLimitName::MaxFrameWidth, u64::from(width))?;
        limits.ensure(DecodeLimitName::MaxFrameHeight, u64::from(height))?;
        let budget = decoded_frame_storage_budget(FrameSize::new(width, height), chroma_format, bytes_per_sample(bit_depth))?;
        for (name, val) in [
            (DecodeLimitName::MaxLumaSamplesPerFrame, budget.luma_samples),
            (DecodeLimitName::MaxDecodedFrameBytes, budget.decoded_bytes),
            (DecodeLimitName::MaxTileCount, 1),
            (DecodeLimitName::MaxTilePayloadBytes, tile_payload_bytes),
        ] { limits.ensure(name, val)?; }
        limits.ensure_allocation_len(DecodeLimitName::MaxDecodedFrameBytes, budget.luma_samples)?;
        limits.ensure_allocation_len(DecodeLimitName::MaxDecodedFrameBytes, budget.chroma_samples_per_plane)?;
        Ok(())
    };

    pub(crate) fn unsupported_with_spec(reason: &'static str, byte_offset: Option<ByteOffset>, message: &'static str, spec_section: &'static str) -> DecodeError =>
        DecodeError::UnsupportedFeature { unsupported: Box::new(DecodeUnsupportedFeature::new(reason, spec_section, message, byte_offset)) };
    pub(crate) fn unsupported(reason: &'static str, byte_offset: Option<ByteOffset>, message: &'static str) -> DecodeError =>
        unsupported_with_spec(reason, byte_offset, message, SPEC_SECTION);
    pub(crate) fn unsupported_at(reason: &'static str, byte_offset: ByteOffset, message: &'static str) -> DecodeError =>
        unsupported(reason, Some(byte_offset), message);
    pub(crate) fn unsupported_feature_at(reason: &'static str, byte_offset: ByteOffset, message: &'static str, spec_section: &'static str) -> DecodeError =>
        unsupported_with_spec(reason, Some(byte_offset), message, spec_section);
    #[doc(hidden)]
    pub fn malformed_tile_payload(byte_offset: ByteOffset, spec_section: &'static str, error: impl core::fmt::Display) -> DecodeError =>
        DecodeError::MalformedSource { issue: DecodeSourceIssue::tile_payload(byte_offset, spec_section, error.to_string()) };
}
