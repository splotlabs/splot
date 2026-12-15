// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Crate-private derivation of tile-payload boundary input from parser facts.

use std::sync::Arc;

use splot_core::Error;
use splot_core::annexb::ObuEnvelope;
use splot_core::bitio::BitReader;
use splot_core::headers::frame::{FrameHeaderCore, FrameHeaderParseStatus};
use splot_core::headers::sequence::SequenceTqEntropyConfig;
use splot_core::headers::tile_group::{
    TileGroupLayout, TileGroupStructure, TileGroupStructureOutcome, parse_tile_group_framing_into,
    parse_tile_group_structure_with_bru,
};
use splot_core::span::ByteOffset;
use splot_core::types::ObuType;

use super::cdf::{FrameCdfSubset, TileCdfPolicyInput};
use super::{
    DecodeTilePayloadPlan, TileCoeffFrameFacts, TileFrameFacts, TileGridFacts,
    TilePayloadBoundaryError, TilePayloadBoundaryInput, TilePayloadScratch,
};
use crate::bitstream::byte_stream::SourceBytes;
use crate::{
    DecodeLimitError, DecodeLimitName, DecodeLimitOp, DecodeLimits, DecodeObuSourceKind,
    DecodePlannedObu,
};

type Res<T> = Result<T, FrameCandidateTileBoundaryError>;
use {
    FrameCandidateTileBoundaryError as E, FrameCandidateTileMalformed as M,
    FrameCandidateTileUnsupportedReason as U,
};

pub_structs! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct FrameCandidateCdfFacts { enable_avg_cdf: bool, avg_cdf_type: bool }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct FrameCandidateTileFacts<'a> {
        obu_type: ObuType, frame_is_intra: bool, is_bridge: bool, tile_cols: u32, tile_rows: u32,
        mi_col_starts: &'a [u32], mi_row_starts: &'a [u32], tile_cols_log2: u8, tile_rows_log2: u8,
        tile_size_bytes: Option<u32>, context_update_tile_id: u32,
        coeff_frame_facts: TileCoeffFrameFacts, disable_cdf_update: bool,
        tile_group_structure_start_bits: u64, use_bru: bool,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct TileGroupPositionFacts { is_first_tile_group: bool, is_last_tile_group: bool }
    #[derive(Clone, Debug)]
    pub(crate) struct FrameCandidateTileBoundaryInput<'payload, 'facts> {
        candidate: &'facts DecodePlannedObu, input_bytes: SourceBytes<'payload>,
        envelope: ObuEnvelope<'payload>, position: TileGroupPositionFacts,
        facts: FrameCandidateTileFacts<'facts>, cdf: FrameCandidateCdfFacts,
        limits: DecodeLimits, initial_cdfs: Option<Arc<FrameCdfSubset>>,
    }
}

error_enums! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum TileFactsKind { Intra, Inter }
    #[derive(Debug, thiserror::Error)]
    pub(crate) enum FrameCandidateTileBoundaryError {
        #[error("malformed frame-candidate tile input: {0}")] Malformed(FrameCandidateTileMalformed),
        #[error("missing parser fact for tile-payload derivation: {fact}")] MissingFact { fact: &'static str },
        #[error("unsupported frame-candidate tile input: {reason}")] Unsupported { reason: FrameCandidateTileUnsupportedReason },
        #[error("frame-candidate tile derivation rejected by resource limit: {0}")] Limit(#[from] DecodeLimitError),
        #[error("tile-payload boundary failed after derivation: {0}")] Boundary(#[from] TilePayloadBoundaryError),
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum EnvelopeField { PayloadSource, Offset, Size, Header, PayloadLen, Payload, IvfFrame }
    #[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
    pub(crate) enum FrameCandidateTileMalformed {
        #[error("candidate/envelope mismatch for {}", field.name())] CandidateEnvelopeMismatch { field: EnvelopeField },
        #[error("declared OBU size {size} is smaller than header size {header_size}")] ObuSizeSmallerThanHeader { size: u32, header_size: u8 },
        #[error("{range} range is outside its source container")] SourceRangeOutOfBounds { range: &'static str },
        #[error("tile-group structure did not complete")] TileGroupStructureIncomplete,
        #[error("tile-group structure is invalid")] TileGroupStructureInvalid,
        #[error("tile-group payload range is not contained in OBU payload")] TileGroupPayloadRangeInvalid,
        #[error("invalid tile-group range {tg_start}..={tg_end}")] TileGroupRangeInvalid { tg_start: u32, tg_end: u32 },
        #[error("tile-group position first={is_first} last={is_last} does not match range {tg_start}..={tg_end} of {num_tiles} tiles")]
        TileGroupPositionMismatch { is_first: bool, is_last: bool, tg_start: u32, tg_end: u32, num_tiles: u64 },
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
    pub(crate) enum FrameCandidateTileUnsupportedReason {
        #[error("candidate_not_frame")] CandidateNotFrame,
        #[error("incomplete_frame_header")] IncompleteFrameHeader,
        #[error("non_intra_frame")] NonIntraFrame,
        #[error("backward_reference_update")] BackwardReferenceUpdate,
    }
}

impl FrameCandidateCdfFacts {
    crate_getters! { #[must_use] pub(crate) const fn new(enable_avg_cdf: bool, avg_cdf_type: bool) -> Self => Self { enable_avg_cdf, avg_cdf_type }; }
}
impl TileGroupPositionFacts {
    crate_getters! { #[must_use] pub(crate) const fn new(is_first_tile_group: bool, is_last_tile_group: bool) -> Self => Self { is_first_tile_group, is_last_tile_group }; }
}
impl<'p, 'f> FrameCandidateTileBoundaryInput<'p, 'f> {
    crate_getters! {
        #[must_use] pub(crate) const fn new(candidate: &'f DecodePlannedObu, input_bytes: SourceBytes<'p>, envelope: ObuEnvelope<'p>, position: TileGroupPositionFacts, facts: FrameCandidateTileFacts<'f>, cdf: FrameCandidateCdfFacts, limits: DecodeLimits) -> Self =>
            Self { candidate, input_bytes, envelope, position, facts, cdf, limits, initial_cdfs: None };
        #[must_use] pub(crate) fn with_initial_cdfs(self, cdfs: Arc<FrameCdfSubset>) -> Self => Self { initial_cdfs: Some(cdfs), ..self };
    }
}
impl TileFactsKind {
    crate_getters! {
        const fn expected_status(self) -> FrameHeaderParseStatus => match self { Self::Intra => FrameHeaderParseStatus::IntraHeaderComplete, Self::Inter => FrameHeaderParseStatus::InterHeaderComplete };
        const fn frame_is_intra(self) -> bool => matches!(self, Self::Intra);
        fn reduced_tx_set(self, core: &FrameHeaderCore) -> Res<usize> => match self {
            Self::Intra => core.intra_tail.as_ref().map(|t| usize::from(t.reduced_tx_set)).ok_or(E::MissingFact { fact: "intra_tail" }),
            Self::Inter => core.inter_tail.as_ref().map(|t| usize::from(t.reduced_tx_set)).ok_or(E::MissingFact { fact: "inter_tail" }),
        };
    }
}
impl EnvelopeField {
    crate_getters! {
        const fn name(self) -> &'static str => match self { Self::PayloadSource => "payload_source", Self::Offset => "offset", Self::Size => "size", Self::Header => "header", Self::PayloadLen => "payload_len", Self::Payload => "payload", Self::IvfFrame => "ivf_frame" };
        pub(crate) const fn reason(self) -> &'static str => match self { Self::PayloadSource => "payload_source_mismatch", Self::Offset => "candidate_offset_mismatch", Self::Size => "candidate_size_mismatch", Self::Header => "candidate_header_mismatch", Self::PayloadLen => "candidate_payload_len_mismatch", Self::Payload => "candidate_payload_mismatch", Self::IvfFrame => "ivf_frame_mismatch" };
    }
}

impl<'a> FrameCandidateTileFacts<'a> {
    pub(crate) fn from_frame_core(
        core: &'a FrameHeaderCore,
        tq: &SequenceTqEntropyConfig,
        path: TileFactsKind,
    ) -> Res<Self> {
        let use_bru = core.inter.as_ref().and_then(|i| i.use_bru) == Some(true);
        for (bad, reason) in [
            (
                core.status != path.expected_status(),
                U::IncompleteFrameHeader,
            ),
            (
                core.frame_is_intra != Some(path.frame_is_intra()),
                U::NonIntraFrame,
            ),
            (core.is_bridge, U::CandidateNotFrame),
            (
                use_bru && core.inter.as_ref().and_then(|i| i.bru_inactive) != Some(false),
                U::BackwardReferenceUpdate,
            ),
        ] {
            if bad {
                return Err(E::Unsupported { reason });
            }
        }
        let ti = core
            .tile_info
            .as_ref()
            .ok_or(E::MissingFact { fact: "tile_info" })?;
        let quant = core.quantization_params.ok_or(E::MissingFact {
            fact: "quantization_params",
        })?;
        let disable_cdf_update = core.disable_cdf_update.ok_or(E::MissingFact {
            fact: "disable_cdf_update",
        })?;
        let lossless = core.lossless_info.ok_or(E::MissingFact {
            fact: "lossless_info",
        })?;
        let coeff_frame_facts = TileCoeffFrameFacts {
            enable_fsc: tq.enable_fsc,
            enable_intra_ist: tq.enable_intra_ist,
            enable_inter_ist: tq.enable_inter_ist,
            enable_chroma_dctonly: tq.enable_chroma_dctonly,
            enable_cctx: tq.enable_cctx,
            reduced_tx_part_set: tq.reduced_tx_part_set,
            reduced_tx_set: path.reduced_tx_set(core)?,
            lossless_array: lossless.lossless_array,
            allow_tcq: lossless.allow_tcq,
            allow_parity_hiding: lossless.allow_parity_hiding,
            base_q_idx: quant.base_q_idx,
        };
        Ok(Self {
            obu_type: core.obu_type,
            frame_is_intra: path.frame_is_intra(),
            is_bridge: false,
            tile_cols: ti.tile_cols,
            tile_rows: ti.tile_rows,
            mi_col_starts: &ti.mi_col_starts,
            mi_row_starts: &ti.mi_row_starts,
            tile_cols_log2: ti.tile_cols_log2,
            tile_rows_log2: ti.tile_rows_log2,
            tile_size_bytes: ti.tile_size_bytes,
            context_update_tile_id: ti.context_update_tile_id,
            coeff_frame_facts,
            disable_cdf_update,
            tile_group_structure_start_bits: add_u64(
                core.consumed_bits,
                1,
                DecodeLimitName::MaxInputBytes,
            )?,
            use_bru,
        })
    }

    #[cfg(test)]
    #[expect(clippy::too_many_arguments)]
    pub(crate) const fn new_for_test(
        obu_type: ObuType,
        frame_is_intra: bool,
        is_bridge: bool,
        tile_cols: u32,
        tile_rows: u32,
        mi_col_starts: &'a [u32],
        mi_row_starts: &'a [u32],
        tile_size_bytes: Option<u32>,
        context_update_tile_id: u32,
        base_q_idx: u32,
        disable_cdf_update: bool,
    ) -> Self {
        Self {
            obu_type,
            frame_is_intra,
            is_bridge,
            tile_cols,
            tile_rows,
            mi_col_starts,
            mi_row_starts,
            tile_cols_log2: 0,
            tile_rows_log2: 0,
            tile_size_bytes,
            context_update_tile_id,
            coeff_frame_facts: TileCoeffFrameFacts::default_for_base_q(base_q_idx),
            disable_cdf_update,
            tile_group_structure_start_bits: 8,
            use_bru: false,
        }
    }
    crate_getters! { pub(crate) const fn with_tile_group_structure_start_bits(self, bits: u64) -> Self => Self { tile_group_structure_start_bits: bits, ..self }; }
}

#[cfg(test)]
pub(crate) fn plan_derived_tile_payload_boundary<'p>(
    input: &FrameCandidateTileBoundaryInput<'p, '_>,
) -> Res<DecodeTilePayloadPlan<'p>> {
    plan_derived_tile_payload_boundary_with_scratch(input, &mut TilePayloadScratch::default())
}

pub(crate) fn plan_derived_tile_payload_boundary_with_scratch<'p>(
    input: &FrameCandidateTileBoundaryInput<'p, '_>,
    scratch: &mut TilePayloadScratch,
) -> Res<DecodeTilePayloadPlan<'p>> {
    validate_candidate(input.candidate, input.input_bytes, input.envelope)?;
    input.limits.ensure_mul(
        DecodeLimitName::MaxTileCount,
        u64::from(input.facts.tile_cols),
        u64::from(input.facts.tile_rows),
    )?;
    validate_supported_frame(input.candidate, input.facts)?;

    let mut bru_actives = Vec::new();
    let st = derive_tile_group_structure(
        input.envelope,
        input.facts,
        input.facts.use_bru.then_some(&mut bru_actives),
    )?;
    let (payload, payload_base) = tile_group_payload_region(input.envelope, st)?;
    if st.tg_end < st.tg_start {
        return Err(E::Malformed(M::TileGroupRangeInvalid {
            tg_start: st.tg_start,
            tg_end: st.tg_end,
        }));
    }
    input.limits.ensure(
        DecodeLimitName::MaxTileCount,
        u64::from(st.tg_end - st.tg_start) + 1,
    )?;
    let total = u64::from(input.facts.tile_cols) * u64::from(input.facts.tile_rows);
    if total == 0
        || input.position.is_first_tile_group != (st.tg_start == 0)
        || input.position.is_last_tile_group != (u64::from(st.tg_end).checked_add(1) == Some(total))
    {
        return Err(E::Malformed(M::TileGroupPositionMismatch {
            is_first: input.position.is_first_tile_group,
            is_last: input.position.is_last_tile_group,
            tg_start: st.tg_start,
            tg_end: st.tg_end,
            num_tiles: total,
        }));
    }

    parse_tile_group_framing_into(
        &mut scratch.framing,
        payload,
        st.tg_start,
        st.tg_end,
        input.facts.tile_size_bytes.unwrap_or(1),
        input.facts.is_bridge,
    );
    let cdf_policy = TileCdfPolicyInput::new(
        input.facts.tile_cols,
        input.facts.tile_rows,
        input.cdf.enable_avg_cdf,
        input.cdf.avg_cdf_type,
        input.facts.context_update_tile_id,
    );
    let mut frame = TileFrameFacts::new(
        input.facts.obu_type,
        input.facts.frame_is_intra,
        input.position.is_last_tile_group,
        input.facts.coeff_frame_facts.base_q_idx,
        input.facts.disable_cdf_update,
    )
    .with_coeff_frame_facts(input.facts.coeff_frame_facts)
    .with_cdf_policy(cdf_policy);
    if let Some(cdfs) = input.initial_cdfs.as_ref() {
        frame = frame.with_initial_cdfs(Arc::clone(cdfs));
    }
    let TilePayloadScratch {
        framing,
        work_units,
        tile_cdfs,
        ..
    } = scratch;
    let grid = TileGridFacts::new(
        input.facts.tile_cols,
        input.facts.tile_rows,
        input.facts.mi_col_starts,
        input.facts.mi_row_starts,
    );
    let b_in =
        TilePayloadBoundaryInput::new(payload, payload_base, framing, grid, frame, input.limits);
    let mut plan = super::plan_tile_payload_boundary_with_storage(&b_in, work_units, tile_cdfs)?;
    plan.payload = input.input_bytes;
    if input.facts.use_bru {
        plan.set_bru_tile_actives(&bru_actives);
    }
    Ok(plan)
}

fn validate_candidate(
    cand: &DecodePlannedObu,
    input_bytes: SourceBytes<'_>,
    env: ObuEnvelope<'_>,
) -> Res<()> {
    use EnvelopeField as F;
    if !cand.role().is_frame_candidate() && !cand.role().is_frame_continuation() {
        return Err(E::Unsupported {
            reason: U::CandidateNotFrame,
        });
    }
    for (ok, field) in [
        (cand.offset() == env.offset, F::Offset),
        (cand.size() == env.size, F::Size),
        (cand.header() == env.header, F::Header),
    ] {
        if !ok {
            return mismatch(field);
        }
    }
    let plen = declared_payload_len(env)?;
    if cand.payload_len() != plen {
        return mismatch(F::PayloadLen);
    }
    if env.payload.len() as u64 != plen {
        return mismatch(F::Payload);
    }
    let poff = checked_payload_offset(env)?;
    let pend = add_u64(poff.get(), plen, DecodeLimitName::MaxInputBytes)?;
    let expected = input_bytes
        .get(poff.get(), pend)
        .ok_or(E::Malformed(M::SourceRangeOutOfBounds { range: "payload" }))?;
    if !core::ptr::eq(expected, env.payload) {
        return mismatch(F::PayloadSource);
    }
    let obu_end = add_u64(
        env.offset.get(),
        u64::from(env.size),
        DecodeLimitName::MaxInputBytes,
    )?;
    match cand.source_kind() {
        DecodeObuSourceKind::AnnexB => {
            if cand.ivf_frame().is_some() {
                return mismatch(F::IvfFrame);
            }
        }
        DecodeObuSourceKind::Ivf => {
            let Some(frame) = cand.ivf_frame() else {
                return mismatch(F::IvfFrame);
            };
            let fstart = frame.frame_payload_offset().get();
            let fend = add_u64(
                fstart,
                u64::from(frame.frame_payload_size()),
                DecodeLimitName::MaxInputBytes,
            )?;
            if env.offset.get() < fstart || obu_end > fend {
                return Err(E::Malformed(M::SourceRangeOutOfBounds {
                    range: "ivf_frame_payload",
                }));
            }
        }
    }
    Ok(())
}

fn tile_group_payload_region(
    env: ObuEnvelope<'_>,
    st: TileGroupStructure,
) -> Res<(&[u8], ByteOffset)> {
    let (TileGroupStructureOutcome::Complete, Some(hdr), Some(psz)) =
        (st.outcome, st.header_bytes, st.payload_size)
    else {
        return Err(E::Malformed(M::TileGroupStructureIncomplete));
    };
    let end_u64 = add_u64(hdr, psz, DecodeLimitName::MaxTilePayloadBytes)?;
    let rerr = || E::Malformed(M::TileGroupPayloadRangeInvalid);
    if end_u64 != declared_payload_len(env)? || end_u64 > env.payload.len() as u64 {
        return Err(rerr());
    }
    let (start, end) = (
        usize::try_from(hdr).map_err(|_| rerr())?,
        usize::try_from(end_u64).map_err(|_| rerr())?,
    );
    let payload = env.payload.get(start..end).ok_or_else(rerr)?;
    let base = super::checked_byte_offset(
        checked_payload_offset(env)?,
        hdr,
        DecodeLimitName::MaxTilePayloadBytes,
    )?;
    Ok((payload, base))
}

fn derive_tile_group_structure(
    env: ObuEnvelope<'_>,
    f: FrameCandidateTileFacts<'_>,
    bru: Option<&mut Vec<bool>>,
) -> Res<TileGroupStructure> {
    let mut reader = BitReader::new(env.payload, checked_payload_offset(env)?);
    let mut bits = f.tile_group_structure_start_bits;
    while bits > 0 {
        let step = bits.min(32) as u32;
        reader.read_bits(step).map_err(map_tg_err)?;
        bits -= u64::from(step);
    }
    let layout = TileGroupLayout::new(f.tile_cols, f.tile_rows, f.tile_cols_log2, f.tile_rows_log2);
    parse_tile_group_structure_with_bru(&mut reader, layout, declared_payload_len(env)?, bru)
        .map_err(map_tg_err)
}

crate_getters! {
    fn mismatch<T>(field: EnvelopeField) -> Res<T> => Err(E::Malformed(M::CandidateEnvelopeMismatch { field }));
    fn map_tg_err(err: Error) -> E => E::Malformed(if matches!(err, Error::UnexpectedEof { .. }) { M::TileGroupStructureIncomplete } else { M::TileGroupStructureInvalid });
    fn validate_supported_frame(cand: &DecodePlannedObu, f: FrameCandidateTileFacts<'_>) -> Res<()> => match (f.is_bridge, f.frame_is_intra, cand.obu_type()) {
        (false, true, ObuType::ClosedLoopKey | ObuType::OpenLoopKey | ObuType::LeadingTileGroup | ObuType::RegularTileGroup)
        | (false, false, ObuType::LeadingTileGroup | ObuType::RegularTileGroup | ObuType::Switch | ObuType::RasFrame) => Ok(()),
        _ => Err(E::Unsupported { reason: U::CandidateNotFrame }),
    };
    fn declared_payload_len(env: ObuEnvelope<'_>) -> Res<u64> => u64::from(env.size).checked_sub(u64::from(env.header.header_size_bytes)).ok_or(E::Malformed(M::ObuSizeSmallerThanHeader { size: env.size, header_size: env.header.header_size_bytes }));
    fn checked_payload_offset(env: ObuEnvelope<'_>) -> Res<ByteOffset> => Ok(ByteOffset::new(add_u64(env.offset.get(), u64::from(env.header.header_size_bytes), DecodeLimitName::MaxInputBytes)?));
    fn add_u64(left: u64, right: u64, name: DecodeLimitName) -> Result<u64, DecodeLimitError> => left.checked_add(right).ok_or(DecodeLimitError::ArithmeticOverflow { name, op: DecodeLimitOp::Add, left, right });
}
