// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Runtime stream and frame-unit scheduling.

use super::{PipelineFrameRate, unsupported, unsupported_at};

use splot_core::annexb::ObuEnvelope;
use splot_core::bitio::BitReader;
use splot_core::headers::frame::{FrameHeaderPrefix, parse_frame_header_prefix};
use splot_core::headers::sequence::SequenceHeaderId;
use splot_core::hls::{MfhId, parse_multi_frame_header};
use splot_core::ivf::IvfHeader;
use splot_core::span::ByteOffset;
use splot_core::types::{GLOBAL_XLAYER_ID, ObuType};

use crate::bitstream::byte_stream::{SourceUnit, UnitBytes, UnitSource, recycle, runtime_obus};
use crate::bitstream::stream_plan::{
    ActiveLayerFilter, CandidateScan, DecodeSourceIssue, is_tile_group_continuation,
};
use crate::error::{DecodeError, Result};
use crate::support::missing_capability_message;
use crate::{DecodeLimits, DecodeOptions, DecodePlannedObu};

type OnSkippedTuFn<'a> = dyn FnMut(&UnitBytes, &[ObuEnvelope<'_>], bool, bool) -> Result<()> + 'a;

pub(super) struct RuntimeStream<'a> {
    source: &'a mut dyn UnitSource,
    buffers: &'a mut Vec<std::sync::Arc<Vec<u8>>>,
    limits: DecodeLimits,
    current: Option<SourceUnit>,
    checked_rap_flags: Option<(bool, bool)>,
    record: usize,
    scan: CandidateScan,
}

impl<'a> RuntimeStream<'a> {
    pub(super) fn new(
        source: &'a mut dyn UnitSource,
        buffers: &'a mut Vec<std::sync::Arc<Vec<u8>>>,
        options: &DecodeOptions,
    ) -> Self {
        Self {
            source,
            buffers,
            limits: options.limits(),
            current: None,
            checked_rap_flags: None,
            record: 0,
            scan: CandidateScan::new(options),
        }
    }
    pub(super) const fn layer_filter(&self) -> &ActiveLayerFilter {
        self.scan.layer_filter()
    }
    pub(super) fn ivf_header(&self) -> Option<IvfHeader> {
        self.source.ivf_header()
    }
    pub(super) fn frame_rate(&self) -> PipelineFrameRate {
        self.ivf_header().map_or(
            PipelineFrameRate::ANNEX_B_DEFAULT,
            PipelineFrameRate::from_ivf_header,
        )
    }
    pub(super) fn props(&self) -> crate::DataProps {
        self.current
            .as_ref()
            .map_or_else(crate::DataProps::default, |unit| unit.props)
    }

    fn advance(&mut self, settle: &mut dyn FnMut() -> Result<()>) -> Result<bool> {
        while self.source.await_input() {
            settle()?;
        }
        let Some(unit) = self.source.next_unit(self.buffers)? else {
            return Ok(false);
        };
        self.checked_rap_flags = None;
        if self.current.replace(unit).is_some() {
            self.record += 1;
        }
        Ok(true)
    }
    pub(super) fn first_unit(&mut self) -> Result<Option<UnitBytes>> {
        Ok(self
            .advance(&mut || Ok(()))?
            .then(|| self.current.as_ref().map(|unit| unit.bytes.clone()))
            .flatten())
    }

    fn next_in_unit(&mut self) -> Result<Option<(DecodePlannedObu, UnitBytes)>> {
        let Some(unit) = &self.current else {
            return Ok(None);
        };
        Ok(self
            .scan
            .next(unit.bytes.view(), unit.ivf_frame, self.limits)?
            .map(|found| (found, unit.bytes.clone())))
    }
    pub(super) fn first_candidate(&mut self) -> Result<Result<DecodePlannedObu>> {
        Ok(self
            .next_in_unit()?
            .map(|(candidate, _)| candidate)
            .ok_or_else(|| {
                unsupported(
                    "missing_frame_candidate",
                    None,
                    "decode runtime requires one selected key frame candidate",
                )
            }))
    }
    pub(super) fn skipped_leading_unit<'b>(
        &self,
        unit: &'b UnitBytes,
        buffer: &mut Vec<ObuEnvelope<'b>>,
    ) -> Result<Option<(bool, bool)>> {
        let filter = self.scan.layer_filter();
        if filter.extended_filtering_disabled()
            || runtime_obus(unit.view(), buffer).is_err()
            || !buffer
                .first()
                .is_some_and(|env| env.header.obu_type == ObuType::TemporalDelimiter)
        {
            return Ok(None);
        }
        let mut saw_frame = false;
        for env in buffer
            .iter()
            .filter(|env| is_frame_obu(env.header.obu_type))
        {
            if filter.is_xlayer_selected(env.header.extended_layer_id) {
                return Ok(None);
            }
            saw_frame = true;
        }
        if !saw_frame {
            return Ok(None);
        }
        let flags = validate_tu_multistream_order(buffer)?;
        self.retain_selected_obus(buffer);
        Ok(Some(flags))
    }

    pub(super) fn rap_flags(&self, unit: &UnitBytes) -> Result<(bool, bool)> {
        if let Some(flags) = self.checked_rap_flags {
            return Ok(flags);
        }
        let mut obus = Vec::new();
        runtime_obus(unit.view(), &mut obus)?;
        validate_tu_multistream_order(&obus)
    }

    pub(super) fn has_unfiltered_multistream_rap(&self, unit: &UnitBytes) -> Result<bool> {
        if self.scan.layer_filter().extended_filtering_disabled() {
            return Ok(false);
        }
        let mut obus = Vec::new();
        runtime_obus(unit.view(), &mut obus)?;
        validate_tu_multistream_order(&obus)?;
        Ok(find_multistream_leading_rap_unit(&obus).is_some())
    }
    pub(super) fn candidate(
        &mut self,
        storage: &mut Vec<ObuEnvelope<'static>>,
        settle: &mut dyn FnMut() -> Result<()>,
        on_skipped: &mut OnSkippedTuFn<'_>,
    ) -> Result<Option<(DecodePlannedObu, UnitBytes)>> {
        let mut skipped: Vec<UnitBytes> = Vec::new();
        let mut fresh = false;
        loop {
            if let Some((candidate, unit)) = self.next_in_unit()? {
                for skipped in &skipped {
                    let mut obus = recycle(core::mem::take(storage));
                    runtime_obus(skipped.view(), &mut obus)?;
                    let (rap, clk) = check_unit(&obus, None)?;
                    self.retain_selected_obus(&mut obus);
                    let result = on_skipped(skipped, &obus, rap, clk);
                    *storage = recycle(obus);
                    result?;
                }
                if fresh {
                    let mut obus = recycle(core::mem::take(storage));
                    runtime_obus(unit.view(), &mut obus)?;
                    self.checked_rap_flags = Some(check_unit(&obus, Some(candidate.obu_type()))?);
                    *storage = recycle(obus);
                }
                return Ok(Some((candidate, unit)));
            }
            if fresh && let Some(unit) = &self.current {
                skipped.push(unit.bytes.clone());
            }
            if !self.advance(settle)? {
                let eof_offset = self.current.as_ref().map_or(ByteOffset::new(0), |unit| {
                    ByteOffset::new(unit.bytes.view().end())
                });
                self.scan.finish_eof(eof_offset)?;
                return Ok(None);
            }
            fresh = true;
        }
    }
    pub(super) fn obus<'s, 'u>(
        &self,
        unit: &'u UnitBytes,
        buffer: &'s mut Vec<ObuEnvelope<'u>>,
    ) -> Result<&'s [ObuEnvelope<'u>]> {
        runtime_obus(unit.view(), buffer)?;
        self.retain_selected_obus(buffer);
        Ok(buffer)
    }
    pub(super) fn leading_obus<'s, 'u>(
        &self,
        unit: &'u UnitBytes,
        buffer: &'s mut Vec<ObuEnvelope<'u>>,
    ) -> Result<&'s [ObuEnvelope<'u>]> {
        runtime_obus(unit.view(), buffer)?;
        require_inter_frame_units(buffer, 1, "unexpected_leading_obu_after_key")?;
        self.retain_selected_obus(buffer);
        Ok(buffer)
    }

    fn retain_selected_obus(&self, buffer: &mut Vec<ObuEnvelope<'_>>) {
        let filter = self.scan.layer_filter();
        buffer.retain(|envelope| filter.is_obu_selected(envelope.header));
    }
    pub(super) fn inter_envelope<'o>(
        &self,
        obus: &'o [ObuEnvelope<'o>],
        candidate: &DecodePlannedObu,
    ) -> Result<(&'o [ObuEnvelope<'o>], ObuEnvelope<'o>)> {
        ivf_inter_envelope(obus, self.record, candidate)
    }
}

fn first_unit_frame_is_key(obus: &[ObuEnvelope<'_>]) -> bool {
    let Some(first) = obus.first() else {
        return false;
    };
    if first.header.obu_type != ObuType::TemporalDelimiter {
        return false;
    }
    let mut index = 1usize;
    while obus.get(index).is_some_and(is_pre_sequence_obu) {
        index += 1;
    }
    if !obus
        .get(index)
        .is_some_and(|envelope| envelope.header.obu_type == ObuType::SequenceHeader)
    {
        return false;
    }
    index = skip_frame_prefix_obus(obus, index + 1);
    obus.get(index)
        .is_some_and(|envelope| envelope.header.obu_type == ObuType::ClosedLoopKey)
}

fn check_unit(obus: &[ObuEnvelope<'_>], candidate: Option<ObuType>) -> Result<(bool, bool)> {
    let mut leading_sequence = false;
    if candidate == Some(ObuType::ClosedLoopKey) {
        for env in obus {
            let kind = env.header.obu_type;
            if is_frame_obu(kind) {
                leading_sequence &= kind == ObuType::ClosedLoopKey;
                break;
            }
            leading_sequence |= kind == ObuType::SequenceHeader;
        }
    }
    if leading_sequence || first_unit_frame_is_key(obus) {
        require_key_ivf_obu_order(obus)?;
    } else {
        require_inter_obu_order(obus)?;
    }
    validate_tu_multistream_order(obus)
}

fn validate_tu_multistream_order(obus: &[ObuEnvelope<'_>]) -> Result<(bool, bool)> {
    let mut saw_msdo = false;
    let mut saw_after_msdo = false;
    let mut last_celu_xlayer: Option<u8> = None;
    let mut has_rap = false;
    let mut has_clk = false;
    for envelope in obus {
        let header = envelope.header;
        match header.obu_type {
            ObuType::TemporalDelimiter => {
                saw_msdo = false;
                saw_after_msdo = false;
                last_celu_xlayer = None;
            }
            ObuType::Msdo => {
                if saw_msdo || saw_after_msdo {
                    return Err(unsupported_at(
                        "unexpected_msdo_order",
                        envelope.offset,
                        "OBU_MSDO must appear at most once immediately after OBU_TEMPORAL_DELIMITER",
                    ));
                }
                saw_msdo = true;
            }
            ObuType::Padding if header.extended_layer_id == GLOBAL_XLAYER_ID => {}
            _ if header.extended_layer_id == GLOBAL_XLAYER_ID => {
                saw_after_msdo = true;
            }
            _ => {
                match header.obu_type {
                    ObuType::ClosedLoopKey => {
                        has_rap = true;
                        has_clk = true;
                    }
                    ObuType::OpenLoopKey | ObuType::RasFrame => has_rap = true,
                    _ => {}
                }
                let id = header.extended_layer_id.get();
                if let Some(prev) = last_celu_xlayer
                    && id < prev
                {
                    return Err(unsupported_at(
                        "unexpected_xlayer_order",
                        envelope.offset,
                        "coded extended layer units must appear in ascending obu_xlayer_id order",
                    ));
                }
                last_celu_xlayer = Some(id);
                saw_after_msdo = true;
            }
        }
    }
    Ok((has_rap, has_clk))
}

fn missing_inter_ivf_obu(offset: Option<ByteOffset>) -> crate::DecodeError {
    unsupported(
        "missing_inter_ivf_obu",
        offset,
        "the planned inter candidate offset was not found in the parsed IVF payloads",
    )
}

fn missing_key_ivf_obu(offset: Option<ByteOffset>) -> crate::DecodeError {
    unsupported(
        "missing_key_ivf_obu",
        offset,
        "the planned key candidate offset was not found in the parsed IVF payloads",
    )
}

pub(crate) fn ivf_inter_envelope<'a>(
    obus: &'a [ObuEnvelope<'a>],
    record: usize,
    candidate: &DecodePlannedObu,
) -> Result<(&'a [ObuEnvelope<'a>], ObuEnvelope<'a>)> {
    let position = obus
        .iter()
        .position(|envelope| envelope.offset == candidate.offset())
        .ok_or_else(|| missing_inter_ivf_obu(Some(candidate.offset())))?;
    inter_frame_envelope(obus, position, record)
}

fn inter_frame_envelope<'a>(
    obus: &'a [ObuEnvelope<'a>],
    position: usize,
    record_index: usize,
) -> Result<(&'a [ObuEnvelope<'a>], ObuEnvelope<'a>)> {
    let inter_envelope = obus[position];
    require_inter_frame_obu(inter_envelope, "missing_inter_frame_obu")?;
    if let Some(start) = prefix_after_previous_inter_frame(position, obus) {
        return Ok((&obus[start..position], inter_envelope));
    }
    if let Some(start) = leading_record_inter_frame_unit_start(record_index, position, obus) {
        return Ok((&obus[start..position], inter_envelope));
    }
    let Some(td_index) = obus[..position]
        .iter()
        .rposition(|envelope| envelope.header.obu_type == ObuType::TemporalDelimiter)
    else {
        return Err(unsupported_at(
            "missing_inter_temporal_delimiter",
            inter_envelope.offset,
            missing_capability_message!("inter.ivf_frame_unit_order"),
        ));
    };
    Ok((&obus[td_index..position], inter_envelope))
}

pub(super) fn key_frame_activation(envelope: ObuEnvelope<'_>) -> Result<FrameHeaderPrefix> {
    let mut reader = BitReader::new(envelope.payload, envelope.payload_offset());
    if reader.read_bit().map_or(true, |flag| flag == 0) {
        return Err(unsupported_at(
            "tile_group_prefix_parse",
            envelope.offset,
            "decode runtime requires a parseable first tile-group prefix",
        ));
    }
    parse_frame_header_prefix(&mut reader, envelope.header.obu_type, None).map_err(|_| {
        unsupported_at(
            "frame_header_parse",
            envelope.offset,
            "decode runtime requires a parseable key frame header",
        )
    })
}

pub(super) fn mfh_sequence_association(
    envelope: ObuEnvelope<'_>,
) -> Result<(MfhId, SequenceHeaderId)> {
    let mut reader = BitReader::new(envelope.payload, envelope.payload_offset());
    let mfh = parse_multi_frame_header(&mut reader).map_err(|_| {
        unsupported_at(
            "multi_frame_header_parse",
            envelope.offset,
            "decode requires a complete multi-frame header OBU",
        )
    })?;
    let id = MfhId::from_raw(mfh.mfh_id_minus_1.saturating_add(1));
    let Some(sequence) = SequenceHeaderId::try_new(mfh.mfh_seq_header_id).filter(|_| id.in_range())
    else {
        return Err(unsupported_at(
            "multi_frame_header_sequence_unavailable",
            envelope.offset,
            "multi-frame header OBU requires valid MFH and sequence header IDs",
        ));
    };
    Ok((id, sequence))
}

pub(super) fn ivf_key_frame_unit<'a>(
    obus: &'a [ObuEnvelope<'a>],
    candidate: &DecodePlannedObu,
    retained_mfh: impl FnOnce(MfhId) -> Option<SequenceHeaderId>,
) -> Result<(
    Option<ObuEnvelope<'a>>,
    &'a [ObuEnvelope<'a>],
    ObuEnvelope<'a>,
)> {
    let position = obus
        .iter()
        .position(|envelope| envelope.offset == candidate.offset())
        .ok_or_else(|| missing_key_ivf_obu(Some(candidate.offset())))?;
    let key_envelope = obus[position];
    if key_envelope.header.obu_type != ObuType::ClosedLoopKey {
        return Err(unsupported_at(
            "unexpected_key_obu_order",
            candidate.offset(),
            missing_capability_message!("frame.sequence repeated_key_frame_unit"),
        ));
    }
    let start = prefix_after_previous_inter_frame(position, obus).unwrap_or(0);
    let activation = key_frame_activation(key_envelope)?;
    let mut sequence_id = activation.referenced_sequence_header_id;
    if !activation.cur_mfh_id.is_zero() {
        for envelope in obus[..position]
            .iter()
            .rev()
            .take_while(|envelope| envelope.header.obu_type != ObuType::TemporalDelimiter)
            .filter(|envelope| {
                envelope.header.obu_type == ObuType::MultiFrameHeader
                    && envelope.header.extended_layer_id == key_envelope.header.extended_layer_id
            })
        {
            let (id, sequence) = mfh_sequence_association(*envelope)?;
            if id == activation.cur_mfh_id {
                sequence_id = Some(sequence);
                break;
            }
        }
        sequence_id = sequence_id.or_else(|| retained_mfh(activation.cur_mfh_id));
    }
    let Some(sequence_id) = sequence_id else {
        return Err(unsupported_at(
            "sequence_header_unavailable",
            key_envelope.offset,
            "closed-loop key requires an available sequence header",
        ));
    };
    let mut sequence = None;
    for envelope in obus[..position]
        .iter()
        .rev()
        .take_while(|envelope| envelope.header.obu_type != ObuType::TemporalDelimiter)
        .filter(|envelope| {
            envelope.header.obu_type == ObuType::SequenceHeader
                && envelope.header.extended_layer_id == key_envelope.header.extended_layer_id
        })
    {
        let mut reader = BitReader::new(envelope.payload, envelope.payload_offset());
        let candidate_id = reader
            .read_uvlc()
            .map_err(|error| DecodeError::MalformedSource {
                issue: DecodeSourceIssue::sequence_header_parse(
                    envelope.offset,
                    "5.4.1",
                    error.to_string(),
                ),
            })?;
        if candidate_id != u32::from(sequence_id.get()) {
            continue;
        }
        sequence = Some(*envelope);
        break;
    }
    Ok((sequence, &obus[start..position], key_envelope))
}

pub(super) fn leading_record_inter_frame_unit_start(
    ivf_frame_index: usize,
    position: usize,
    obus: &[ObuEnvelope<'_>],
) -> Option<usize> {
    if ivf_frame_index != 0 {
        return None;
    }
    let Ok((_, frame_unit_len)) = require_leading_frame_unit(obus) else {
        return None;
    };
    let mut index = frame_unit_len;
    while index <= position {
        let unit_start = index;
        index = skip_frame_prefix_obus(obus, index);
        let envelope = obus.get(index)?;
        if !is_frame_obu(envelope.header.obu_type) {
            return None;
        }
        if index == position {
            return Some(unit_start);
        }
        index = skip_frame_suffix_obus(obus, index + 1);
    }
    None
}

fn require_key_ivf_obu_order(obus: &[ObuEnvelope<'_>]) -> Result<()> {
    let (_, indices) = require_key_frame_unit(obus)?;
    require_inter_frame_units(obus, indices.suffix_end, "unexpected_leading_obu_after_key")
}

pub(super) fn require_inter_frame_units(
    obus: &[ObuEnvelope<'_>],
    mut index: usize,
    reason: &'static str,
) -> Result<()> {
    while index < obus.len() {
        if obus[index].header.obu_type == ObuType::TemporalDelimiter {
            index += 1;
        }
        index = skip_frame_prefix_obus(obus, index);
        let Some(envelope) = obus.get(index).copied() else {
            return Err(unsupported_at(
                reason,
                obus.last()
                    .map_or(ByteOffset::new(0), |envelope| envelope.offset),
                missing_capability_message!("inter.ivf_frame_unit_order"),
            ));
        };
        if envelope.header.obu_type != ObuType::ClosedLoopKey {
            require_inter_frame_obu(envelope, reason)?;
        }
        index = skip_frame_suffix_obus(obus, index + 1);
    }
    Ok(())
}

pub(super) fn skip_frame_prefix_obus(obus: &[ObuEnvelope<'_>], mut index: usize) -> usize {
    while obus.get(index).is_some_and(is_frame_prefix_obu) {
        index += 1;
    }
    index
}

fn skip_frame_suffix_obus(obus: &[ObuEnvelope<'_>], mut index: usize) -> usize {
    while obus.get(index).is_some_and(is_frame_suffix_obu) {
        index += 1;
    }
    index
}

fn is_frame_prefix_obu(envelope: &ObuEnvelope<'_>) -> bool {
    is_pre_sequence_obu(envelope)
        || matches!(
            envelope.header.obu_type,
            ObuType::SequenceHeader
                | ObuType::ContentInterpretation
                | ObuType::MultiFrameHeader
                | ObuType::BufferRemovalTiming
                | ObuType::QuantizationMatrix
                | ObuType::FilmGrain
        )
}

fn is_frame_suffix_obu(envelope: &ObuEnvelope<'_>) -> bool {
    envelope.header.obu_type == ObuType::Padding
        || is_tile_group_continuation(envelope)
        || matches!(
            envelope.header.obu_type,
            ObuType::MetadataShort | ObuType::MetadataGroup
        ) && envelope
            .payload
            .first()
            .is_some_and(|first| first & 0x80 != 0)
}

pub(super) fn require_inter_obu_order(obus: &[ObuEnvelope<'_>]) -> Result<()> {
    const REASON: &str = "unexpected_inter_obu_order";
    let Some(first) = obus.first().copied() else {
        return Ok(());
    };
    require_obu_type(first, ObuType::TemporalDelimiter, REASON)?;
    require_inter_frame_units(obus, 1, REASON)
}

fn prefix_after_previous_inter_frame(position: usize, obus: &[ObuEnvelope<'_>]) -> Option<usize> {
    let previous = obus[..position]
        .iter()
        .rposition(|envelope| is_frame_obu(envelope.header.obu_type))?;
    Some(skip_frame_suffix_obus(obus, previous.saturating_add(1)))
}
#[cfg(test)]
pub(crate) fn require_minimal_obu_order<'a>(
    obus: &'a [ObuEnvelope<'a>],
) -> Result<[ObuEnvelope<'a>; 3]> {
    let indices = minimal_frame_unit_indices(obus)?;
    Ok([obus[0], obus[indices.sequence], obus[indices.frame]])
}

pub(super) fn require_leading_frame_unit<'a>(
    obus: &'a [ObuEnvelope<'a>],
) -> Result<([ObuEnvelope<'a>; 3], usize)> {
    validate_tu_multistream_order(obus)?;
    match require_frame_unit(
        obus,
        &[
            ObuType::ClosedLoopKey,
            ObuType::OpenLoopKey,
            ObuType::RasFrame,
        ],
        "missing_random_access_frame",
        "decode runtime requires a closed-loop key, open-loop key, or RAS random-access frame",
    ) {
        Ok((frame_unit, indices)) => Ok((frame_unit, indices.suffix_end)),
        Err(error) => {
            if let Some(found) = find_multistream_leading_rap_unit(obus) {
                Ok((found, obus.len()))
            } else {
                Err(error)
            }
        }
    }
}

fn find_multistream_leading_rap_unit<'a>(
    obus: &'a [ObuEnvelope<'a>],
) -> Option<[ObuEnvelope<'a>; 3]> {
    let first = *obus.first()?;
    if first.header.obu_type != ObuType::TemporalDelimiter {
        return None;
    }
    let has_multistream_hls = obus.iter().any(|env| {
        env.header.extended_layer_id == GLOBAL_XLAYER_ID
            && matches!(
                env.header.obu_type,
                ObuType::Msdo | ObuType::LayerConfigurationRecord
            )
    });
    if !has_multistream_hls {
        return None;
    }
    for (idx, seq) in obus.iter().enumerate().skip(1) {
        if seq.header.obu_type != ObuType::SequenceHeader
            || seq.header.extended_layer_id == GLOBAL_XLAYER_ID
        {
            continue;
        }
        let xlayer = seq.header.extended_layer_id;
        let frame_idx = skip_frame_prefix_obus(obus, idx + 1);
        if let Some(frame) = obus.get(frame_idx).copied()
            && frame.header.extended_layer_id == xlayer
            && matches!(
                frame.header.obu_type,
                ObuType::ClosedLoopKey | ObuType::OpenLoopKey | ObuType::RasFrame
            )
        {
            return Some([first, *seq, frame]);
        }
    }
    None
}

fn require_key_frame_unit<'a>(
    obus: &'a [ObuEnvelope<'a>],
) -> Result<([ObuEnvelope<'a>; 3], MinimalFrameUnitIndices)> {
    require_frame_unit(
        obus,
        &[ObuType::ClosedLoopKey, ObuType::OpenLoopKey],
        "missing_key_frame",
        missing_capability_message!("frame.sequence repeated_key_frame_unit"),
    )
}

fn require_frame_unit<'a>(
    obus: &'a [ObuEnvelope<'a>],
    frames: &[ObuType],
    reason: &'static str,
    message: &'static str,
) -> Result<([ObuEnvelope<'a>; 3], MinimalFrameUnitIndices)> {
    let indices = minimal_frame_unit_indices(obus)?;
    let frame_unit = [obus[0], obus[indices.sequence], obus[indices.frame]];
    require_obu_type(
        frame_unit[0],
        ObuType::TemporalDelimiter,
        "missing_temporal_delimiter",
    )?;
    require_obu_type(
        frame_unit[1],
        ObuType::SequenceHeader,
        "missing_sequence_header",
    )?;
    if !frames.contains(&frame_unit[2].header.obu_type) {
        return Err(unsupported_at(reason, frame_unit[2].offset, message));
    }
    Ok((frame_unit, indices))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct MinimalFrameUnitIndices {
    sequence: usize,
    frame: usize,
    suffix_end: usize,
}

#[cfg(test)]
pub(super) fn leading_prefix_obus<'a>(
    obus: &'a [ObuEnvelope<'a>],
) -> Result<&'a [ObuEnvelope<'a>]> {
    let indices = minimal_frame_unit_indices(obus)?;
    Ok(&obus[..indices.frame])
}

fn is_pre_sequence_obu(envelope: &ObuEnvelope<'_>) -> bool {
    matches!(
        envelope.header.obu_type,
        ObuType::Msdo
            | ObuType::LayerConfigurationRecord
            | ObuType::OperatingPointSet
            | ObuType::AtlasSegment
            | ObuType::Padding
    ) || matches!(
        envelope.header.obu_type,
        ObuType::MetadataShort | ObuType::MetadataGroup
    ) && envelope
        .payload
        .first()
        .is_some_and(|first| first & 0x80 == 0)
}

fn minimal_frame_unit_indices(obus: &[ObuEnvelope<'_>]) -> Result<MinimalFrameUnitIndices> {
    let mut sequence = 1usize;
    while obus.get(sequence).is_some_and(is_pre_sequence_obu) {
        sequence += 1;
    }
    let frame = skip_frame_prefix_obus(obus, sequence + 1);
    if frame >= obus.len() {
        return Err(unsupported(
            "unexpected_obu_order",
            None,
            "decode runtime requires a leading temporal delimiter, optional operating-point metadata, sequence header, optional film-grain state, and closed-loop-key OBU",
        ));
    }
    Ok(MinimalFrameUnitIndices {
        sequence,
        frame,
        suffix_end: skip_frame_suffix_obus(obus, frame + 1),
    })
}

pub(super) fn suffix_after_candidate<'a>(
    obus: &'a [ObuEnvelope<'a>],
    candidate: &DecodePlannedObu,
) -> Result<&'a [ObuEnvelope<'a>]> {
    let position = obus
        .iter()
        .position(|envelope| envelope.offset == candidate.offset())
        .ok_or_else(|| {
            unsupported_at(
                "missing_frame_suffix_candidate",
                candidate.offset(),
                "planned frame candidate was not found while resolving suffix metadata",
            )
        })?;
    let mut start = position + 1;
    while obus.get(start).is_some_and(|envelope| {
        envelope.header.obu_type == candidate.obu_type()
            && envelope.header.extended_layer_id == candidate.header().extended_layer_id
            && envelope.header.embedded_layer_id == candidate.header().embedded_layer_id
            && envelope.header.temporal_layer_id == candidate.header().temporal_layer_id
            && envelope
                .payload
                .first()
                .is_some_and(|first| first & 0x80 == 0)
    }) {
        start += 1;
    }
    let end = skip_frame_suffix_obus(obus, start);
    Ok(&obus[start..end])
}

pub(super) fn require_obu_type(
    envelope: ObuEnvelope<'_>,
    expected: ObuType,
    reason: &'static str,
) -> Result<()> {
    if envelope.header.obu_type == expected {
        Ok(())
    } else {
        Err(unsupported_at(
            reason,
            envelope.offset,
            missing_capability_message!("obu.order minimal_frame_unit"),
        ))
    }
}

const fn is_inter_frame_obu(obu_type: ObuType) -> bool {
    obu_type.is_regular_frame() || obu_type.is_leading_frame()
}

const fn is_frame_obu(obu_type: ObuType) -> bool {
    is_inter_frame_obu(obu_type) || matches!(obu_type, ObuType::ClosedLoopKey)
}

pub(super) fn require_inter_frame_obu(
    envelope: ObuEnvelope<'_>,
    reason: &'static str,
) -> Result<()> {
    if is_inter_frame_obu(envelope.header.obu_type) {
        Ok(())
    } else {
        Err(unsupported_at(
            reason,
            envelope.offset,
            missing_capability_message!("obu.order minimal_frame_unit"),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ExtendedLayerSelection;
    use crate::bitstream::byte_stream::ReaderUnits;
    use splot_core::types::ExtendedLayerId;

    #[test]
    fn skipped_leading_layer_retains_each_global_obu_once() {
        let options = DecodeOptions::default().with_extended_layer_selection(
            ExtendedLayerSelection::Target(ExtendedLayerId::from_bits(3)),
        );
        let mut source = ReaderUnits::new(&[][..], options.limits());
        let mut buffers = Vec::new();
        let stream = RuntimeStream::new(&mut source, &mut buffers, &options);
        let unit = UnitBytes::new(
            vec![
                1,
                ObuType::TemporalDelimiter.raw() << 2,
                1,
                ObuType::Msdo.raw() << 2,
                1,
                ObuType::ClosedLoopKey.raw() << 2,
            ]
            .into(),
            9,
        );
        let mut obus = Vec::new();
        assert_eq!(
            stream.skipped_leading_unit(&unit, &mut obus).unwrap(),
            Some((true, true))
        );
        assert_eq!(obus.len(), 2);
        assert_eq!(obus[0].offset, ByteOffset::new(10));
        assert_eq!(obus[1].offset, ByteOffset::new(12));
    }
}
