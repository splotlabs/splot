// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Tile-group boundary planning and frame-header continuation checks.

use std::sync::Arc;

use splot_core::annexb::ObuEnvelope;
use splot_core::bitio::BitReader;
use splot_core::headers::frame::FrameHeaderCore;
use splot_core::headers::sequence::SequenceHeader;
use splot_core::headers::tile_group::{
    FrameHeaderCopyOutcome, RecordedFrameHeaderBits, parse_frame_header_copy,
};

use super::runtime_support::{decode_tile_boundary_error as boundary_err, unsupported_at};
use crate::bitstream::byte_stream::SourceBytes;
use crate::bitstream::tile_payload::{
    DecodeTilePayloadPlan, FrameCandidateCdfFacts, FrameCandidateTileBoundaryError,
    FrameCandidateTileBoundaryInput, FrameCandidateTileFacts, FrameCdfSubset, TileFactsKind,
    TileGroupPositionFacts, TilePayloadScratch, plan_derived_tile_payload_boundary_with_scratch,
};
use crate::error::Result;
use crate::{DecodeOptions, DecodePlannedObu};

def_fns! {
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn derive_tile_plan_with['p](cand: &DecodePlannedObu, bytes: SourceBytes<'p>, seq: &SequenceHeader, core: &FrameHeaderCore, options: &DecodeOptions, kind: TileFactsKind, initial_cdfs: Option<&Arc<FrameCdfSubset>>, scratch: &mut TilePayloadScratch) -> Result<DecodeTilePayloadPlan<'p>> => {
        let env = planned_envelope(bytes, cand)?;
        let tq = seq.transform_quant_entropy.as_ref().ok_or_else(|| unsupported_at("missing_tq_entropy_config", env.offset, "decode runtime requires sequence transform/quant/entropy config"))?;
        let facts = FrameCandidateTileFacts::from_frame_core(core, tq, kind).map_err(|err| boundary_err(err, env.offset))?;
        let cdf = FrameCandidateCdfFacts::new(tq.enable_avg_cdf, tq.avg_cdf_type != 0);
        let mut groups = crate::bitstream::stream_plan::tile_group_continuations(bytes, cand).peekable();
        let has_cont = groups.peek().is_some();
        record_frame_header(env, core, has_cont, &mut scratch.header)?;
        let plan_group = |cand: &DecodePlannedObu, env: ObuEnvelope<'p>, facts, pos, sc: &mut _| {
            let mut input = FrameCandidateTileBoundaryInput::new(cand, bytes, env, pos, facts, cdf, options.limits());
            if let Some(cdfs) = initial_cdfs { input = input.with_initial_cdfs(Arc::clone(cdfs)); }
            plan_derived_tile_payload_boundary_with_scratch(&input, sc).map_err(|err| boundary_err(err, env.offset))
        };
        let mut plan = plan_group(cand, env, facts, TileGroupPositionFacts::new(true, !has_cont), scratch)?;
        while let Some((group, env)) = groups.next() {
            let bits = continuation_structure_start_bits(env, &scratch.header)?;
            core::mem::swap(&mut scratch.work_units, &mut scratch.continuation_work_units);
            let cont = plan_group(&group, env, facts.with_tile_group_structure_start_bits(bits), TileGroupPositionFacts::new(false, groups.peek().is_none()), scratch)?;
            plan.append_continuation(cont, &mut scratch.continuation_work_units).map_err(FrameCandidateTileBoundaryError::from).map_err(|err| boundary_err(err, env.offset))?;
        }
        Ok(plan)
    };

    fn planned_envelope['a](bytes: SourceBytes<'a>, planned: &DecodePlannedObu) -> Result<ObuEnvelope<'a>> => {
        let start = planned.offset().get();
        let payload = start.checked_add(u64::from(planned.header().header_size_bytes)).zip(start.checked_add(u64::from(planned.size()))).and_then(|(ps, end)| bytes.get(ps, end))
            .ok_or_else(|| unsupported_at("source_range_out_of_bounds", planned.offset(), "planned tile-group payload is outside the decode input"))?;
        Ok(ObuEnvelope { offset: planned.offset(), size: planned.size(), header: planned.header(), payload })
    };

    fn record_frame_header(env: ObuEnvelope<'_>, core: &FrameHeaderCore, continuations: bool, header: &mut RecordedFrameHeaderBits) -> Result<()> => {
        let mut reader = BitReader::new(env.payload, env.payload_offset());
        if reader.read_bit().ok() != Some(1) {
            return Err(unsupported_at("missing_first_tile_group", env.offset, "coded frame must begin with is_first_tile_group equal to 1"));
        }
        let truncated = || unsupported_at("frame_header_copy_source_truncated", env.offset, "first tile-group frame header could not be recorded for continuation validation");
        if reader.remaining_bits() < core.consumed_bits { return Err(truncated()); }
        if continuations { header.record_into(&mut reader, core.consumed_bits).map_err(|_| truncated())?; }
        Ok(())
    };

    pub(super) fn continuation_structure_start_bits(env: ObuEnvelope<'_>, recorded: &RecordedFrameHeaderBits) -> Result<u64> => {
        let err = |reason, msg| unsupported_at(reason, env.offset, msg);
        let mut reader = BitReader::new(env.payload, env.payload_offset());
        if reader.read_bit().ok() != Some(0) { return Err(err("unexpected_first_tile_group", "tile-group continuation must set is_first_tile_group to 0")); }
        if reader.read_bit().map_err(|_| err("tile_group_prefix_parse", "tile-group continuation ends before frame_header_present_flag"))? != 0 {
            let (reason, msg) = match parse_frame_header_copy(&mut reader, recorded) {
                FrameHeaderCopyOutcome::Matches => return Ok(reader.consumed_bits()),
                FrameHeaderCopyOutcome::Mismatch { .. } => ("frame_header_copy_mismatch", "tile-group continuation frame_header_copy differs from the first group"),
                FrameHeaderCopyOutcome::Truncated { .. } => ("frame_header_copy_truncated", "tile-group continuation ends inside frame_header_copy"),
                _ => ("frame_header_copy_invalid", "tile-group continuation frame_header_copy is invalid"),
            };
            return Err(err(reason, msg));
        }
        Ok(reader.consumed_bits())
    };
}
