// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::headers::frame::FrameSize;
use splot_core::headers::sequence::ChromaFormatIdc;
use splot_core::span::ByteOffset;
use splot_recon::BitDepth;

use crate::DecodeLimitName;
use crate::bitstream::stream_plan::{DecodeSourceIssue, DecodeSourceIssueKind};
use crate::bitstream::tile_payload::{
    FrameCandidateTileBoundaryError as TileErr, FrameCandidateTileMalformed as TileMal,
    FrameCandidateTileUnsupportedReason, TilePayloadBoundaryError as Boundary,
};
use crate::error::{DecodeError, DecodeHeaderStateError, DecodeUnsupportedFeature, Result};
use crate::support::pipeline_limits::decoded_frame_storage_budget;

use super::bytes_per_sample;

const SPEC_SECTION: &str = "7.1";

def_fns! {
    pub(super) fn decode_tile_boundary_error(error: TileErr, offset: ByteOffset) -> DecodeError => match error {
        TileErr::Limit(source) | TileErr::Boundary(Boundary::Limit(source)) => DecodeError::Limit { source },
        TileErr::Malformed(TileMal::CandidateEnvelopeMismatch { .. } | TileMal::ObuSizeSmallerThanHeader { .. } | TileMal::SourceRangeOutOfBounds { .. }) =>
            invariant("a planned tile group does not match its OBU"),
        TileErr::Malformed(error) => malformed_tile_payload(offset, "5.19", error),
        TileErr::Boundary(Boundary::Malformed(error)) => malformed_tile_payload(offset, "5.20.1", error),
        TileErr::Boundary(Boundary::Symbol(error)) => malformed_tile_payload(offset, "5.20.1", error),
        TileErr::MissingFact { fact } => invariant(fact),
        TileErr::Unsupported { reason: FrameCandidateTileUnsupportedReason::BackwardReferenceUpdate } =>
            unsupported_with_spec("backward_reference_update", Some(offset), "decode runtime requires active use_bru == 1 frames with bru_inactive == 0", "5.20.2.1"),
        TileErr::Unsupported { .. } | TileErr::Boundary(Boundary::Unsupported(_) | Boundary::Cdf(_)) => invariant("a tile group reached the tile planner without a decodable frame header"),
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

    #[cold] #[inline(never)]
    pub(crate) fn unsupported_with_spec(reason: &'static str, byte_offset: Option<ByteOffset>, message: &'static str, spec_section: &'static str) -> DecodeError =>
        DecodeError::UnsupportedFeature { unsupported: Box::new(DecodeUnsupportedFeature::new(reason, spec_section, message, byte_offset)) };
    pub(crate) fn unsupported(r: &'static str, o: Option<ByteOffset>, m: &'static str) -> DecodeError => unsupported_with_spec(r, o, m, SPEC_SECTION);
    pub(crate) fn unsupported_at(r: &'static str, o: ByteOffset, m: &'static str) -> DecodeError => unsupported(r, Some(o), m);
    pub(crate) fn unsupported_feature_at(r: &'static str, o: ByteOffset, m: &'static str, s: &'static str) -> DecodeError => unsupported_with_spec(r, Some(o), m, s);
    #[cold] #[inline(never)]
    fn nonconforming_at(r: &'static str, o: Option<ByteOffset>, m: &str, s: &'static str) -> DecodeError =>
        DecodeError::MalformedSource { issue: DecodeSourceIssue::new(DecodeSourceIssueKind::FrameUnitConformanceError, Some(r), Some(s), o, None, m.to_owned()) };
    /// Input that parses but breaks the OBU order, an availability rule or a semantic constraint of `spec_section`.
    pub(crate) fn nonconforming(r: &'static str, o: impl Into<Option<ByteOffset>>, m: &str, s: &'static str) -> DecodeError => nonconforming_at(r, o.into(), m, s);
    /// An OBU that does not parse; syntax that the parser does not have yet stays an unsupported feature.
    #[cold] #[inline(never)]
    pub(crate) fn unparsable(o: ByteOffset, s: &'static str, error: splot_core::Error) -> DecodeError => match error {
        splot_core::Error::Unimplemented { feature } => unsupported_feature_at(feature, o, "the parser does not cover this syntax", s),
        error => DecodeError::MalformedSource { issue: DecodeSourceIssue::obu_payload_parse(o, s, error.to_string()) },
    };
    /// Decoder state that no input can cause.
    #[cold] #[inline(never)]
    pub(crate) fn invariant(detail: &'static str) -> DecodeError => DecodeHeaderStateError::InvalidPipelineState { detail }.into();
    #[cold] #[inline(never)]
    fn malformed_tile_payload_dyn(o: ByteOffset, s: &'static str, e: &dyn core::fmt::Display) -> DecodeError =>
        DecodeError::MalformedSource { issue: DecodeSourceIssue::tile_payload(o, s, e.to_string()) };
    #[doc(hidden)]
    pub fn malformed_tile_payload(o: ByteOffset, s: &'static str, e: impl core::fmt::Display) -> DecodeError => malformed_tile_payload_dyn(o, s, &e);
}
