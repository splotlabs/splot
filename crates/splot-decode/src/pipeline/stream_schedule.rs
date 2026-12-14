// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Runtime stream and frame-unit scheduling.

use splot_core::annexb::ObuEnvelope;
use splot_core::bitio::BitReader;
use splot_core::headers::frame::{FrameHeaderPrefix, parse_frame_header_prefix};
use splot_core::headers::sequence::SequenceHeaderId;
use splot_core::hls::{MfhId, parse_multi_frame_header};
use splot_core::span::ByteOffset;
use splot_core::types::{GLOBAL_XLAYER_ID, ObuType};

use super::{unsupported, unsupported_at};
use crate::DecodePlannedObu;
use crate::bitstream::stream_plan::{
    ActiveLayerFilter, DecodeSourceIssue, is_coded_frame_obu, is_tile_group_continuation,
};
use crate::error::{DecodeError, Result};
use crate::support::missing_capability_message;

pub_structs! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    struct MinimalFrameUnitIndices { sequence: usize, frame: usize, suffix_end: usize }
}

#[cfg(test)]
pub(crate) fn require_minimal_obu_order<'a>(
    obus: &[ObuEnvelope<'a>],
) -> Result<[ObuEnvelope<'a>; 3]> {
    let idx = minimal_frame_unit_indices(obus)?;
    Ok([obus[0], obus[idx.sequence], obus[idx.frame]])
}
#[cfg(test)]
pub(super) fn leading_prefix_obus<'a>(
    obus: &'a [ObuEnvelope<'a>],
) -> Result<&'a [ObuEnvelope<'a>]> {
    let idx = minimal_frame_unit_indices(obus)?;
    Ok(&obus[..idx.frame])
}

def_fns! {
    pub(super) fn skipped_leading_unit(filter: &ActiveLayerFilter, obus: &mut Vec<ObuEnvelope<'_>>) -> Result<Option<(bool, bool)>> => {
        if filter.extended_filtering_disabled() || !obus.first().is_some_and(|e| e.header.obu_type == ObuType::TemporalDelimiter) {
            return Ok(None);
        }
        let mut saw_frame = false;
        for env in obus.iter().filter(|e| is_coded_frame_obu(e.header.obu_type)) {
            if filter.is_xlayer_selected(env.header.extended_layer_id) { return Ok(None); }
            saw_frame = true;
        }
        if !saw_frame { return Ok(None); }
        let flags = check_unit(obus, None)?;
        obus.retain(|e| filter.is_obu_selected(e.header));
        Ok(Some(flags))
    };
    pub(super) fn filter_record['a](filter: &ActiveLayerFilter, obus: &[ObuEnvelope<'a>], storage: &mut Vec<ObuEnvelope<'a>>) -> Result<bool> => {
        let Some(first) = obus.iter().position(|e| !filter.is_obu_selected(e.header)) else { return Ok(false) };
        storage.clear();
        for &env in obus[..first].iter().chain(obus[first + 1..].iter().filter(|e| filter.is_obu_selected(e.header))) {
            super::store_obu(storage, env)?;
        }
        Ok(true)
    };
    fn first_unit_frame_is_key(obus: &[ObuEnvelope<'_>]) -> bool => {
        if !obus.first().is_some_and(|e| e.header.obu_type == ObuType::TemporalDelimiter) { return false; }
        let mut idx = 1usize;
        while obus.get(idx).is_some_and(is_pre_sequence_obu) { idx += 1; }
        if !obus.get(idx).is_some_and(|e| e.header.obu_type == ObuType::SequenceHeader) { return false; }
        idx = skip_frame_prefix_obus(obus, idx + 1);
        obus.get(idx).is_some_and(|e| e.header.obu_type == ObuType::ClosedLoopKey)
    };
    pub(super) fn check_unit(obus: &[ObuEnvelope<'_>], candidate: Option<ObuType>) -> Result<(bool, bool)> => {
        let mut leading_seq = false;
        if candidate == Some(ObuType::ClosedLoopKey) {
            for env in obus {
                let kind = env.header.obu_type;
                if is_coded_frame_obu(kind) { leading_seq &= kind == ObuType::ClosedLoopKey; break; }
                leading_seq |= kind == ObuType::SequenceHeader;
            }
        }
        if leading_seq || first_unit_frame_is_key(obus) { require_key_ivf_obu_order(obus)?; }
        else { require_inter_obu_order(obus)?; }
        validate_tu_multistream_order(obus)
    };
    pub(super) fn validate_tu_multistream_order(obus: &[ObuEnvelope<'_>]) -> Result<(bool, bool)> => {
        let (mut saw_msdo, mut saw_after, mut last_xl, mut has_rap, mut has_clk) = (false, false, None::<u8>, false, false);
        for env in obus {
            let hdr = env.header;
            match hdr.obu_type {
                ObuType::TemporalDelimiter => { saw_msdo = false; saw_after = false; last_xl = None; }
                ObuType::Msdo => {
                    if saw_msdo || saw_after {
                        return Err(unsupported_at("unexpected_msdo_order", env.offset, "OBU_MSDO must appear at most once immediately after OBU_TEMPORAL_DELIMITER"));
                    }
                    saw_msdo = true;
                }
                ObuType::Padding if hdr.extended_layer_id == GLOBAL_XLAYER_ID => {}
                _ if hdr.extended_layer_id == GLOBAL_XLAYER_ID => saw_after = true,
                _ => {
                    match hdr.obu_type {
                        ObuType::ClosedLoopKey => { has_rap = true; has_clk = true; }
                        ObuType::OpenLoopKey | ObuType::RasFrame => has_rap = true,
                        _ => {}
                    }
                    let id = hdr.extended_layer_id.get();
                    if let Some(prev) = last_xl && id < prev {
                        return Err(unsupported_at("unexpected_xlayer_order", env.offset, "coded extended layer units must appear in ascending obu_xlayer_id order"));
                    }
                    last_xl = Some(id);
                    saw_after = true;
                }
            }
        }
        Ok((has_rap, has_clk))
    };
    pub(crate) fn frame_position(obus: &[ObuEnvelope<'_>], cand: &DecodePlannedObu) -> Result<usize> =>
        obus.binary_search_by_key(&cand.offset(), |e| e.offset).map_err(|_| {
            let (reason, msg) = if cand.obu_type() == ObuType::ClosedLoopKey {
                ("missing_key_ivf_obu", "the planned key candidate offset was not found in the parsed IVF payloads")
            } else {
                ("missing_inter_ivf_obu", "the planned inter candidate offset was not found in the parsed IVF payloads")
            };
            unsupported_at(reason, cand.offset(), msg)
        });
    pub(crate) fn frame_prefix['a](obus: &'a [ObuEnvelope<'a>], pos: usize) -> Result<&'a [ObuEnvelope<'a>]> => {
        let frame = obus[pos];
        let start = if let Some(prev) = obus[..pos].iter().rposition(|e| is_coded_frame_obu(e.header.obu_type)) {
            skip_frame_suffix_obus(obus, prev + 1)
        } else if frame.header.obu_type == ObuType::ClosedLoopKey {
            0
        } else {
            obus[..pos].iter().rposition(|e| e.header.obu_type == ObuType::TemporalDelimiter)
                .ok_or_else(|| unsupported_at("missing_inter_temporal_delimiter", frame.offset, missing_capability_message!("inter.ivf_frame_unit_order")))?
        };
        Ok(&obus[start..pos])
    };
    pub(super) fn key_frame_activation(env: ObuEnvelope<'_>) -> Result<FrameHeaderPrefix> => {
        let mut reader = BitReader::new(env.payload, env.payload_offset());
        if reader.read_bit().ok() != Some(1) {
            return Err(unsupported_at("tile_group_prefix_parse", env.offset, "decode runtime requires a parseable first tile-group prefix"));
        }
        parse_frame_header_prefix(&mut reader, env.header.obu_type, None)
            .map_err(|_| unsupported_at("frame_header_parse", env.offset, "decode runtime requires a parseable key frame header"))
    };
    pub(super) fn mfh_sequence_association(env: ObuEnvelope<'_>) -> Result<(MfhId, SequenceHeaderId)> => {
        let mut reader = BitReader::new(env.payload, env.payload_offset());
        let mfh = parse_multi_frame_header(&mut reader)
            .map_err(|_| unsupported_at("multi_frame_header_parse", env.offset, "decode requires a complete multi-frame header OBU"))?;
        let id = MfhId::from_raw(mfh.mfh_id_minus_1.saturating_add(1));
        let Some(seq) = SequenceHeaderId::try_new(mfh.mfh_seq_header_id).filter(|_| id.in_range()) else {
            return Err(unsupported_at("multi_frame_header_sequence_unavailable", env.offset, "multi-frame header OBU requires valid MFH and sequence header IDs"));
        };
        Ok((id, seq))
    };
    pub(super) fn key_sequence_envelope['a](
        obus: &[ObuEnvelope<'a>], pos: usize, retained_mfh: impl FnOnce(MfhId) -> Option<SequenceHeaderId>,
    ) -> Result<Option<ObuEnvelope<'a>>> => {
        let key_env = obus[pos];
        let act = key_frame_activation(key_env)?;
        let mut seq_id = act.referenced_sequence_header_id;
        let same_tu_xlayer = |kind| obus[..pos].iter().rev()
            .take_while(|e| e.header.obu_type != ObuType::TemporalDelimiter)
            .filter(move |e| e.header.obu_type == kind && e.header.extended_layer_id == key_env.header.extended_layer_id);
        if !act.cur_mfh_id.is_zero() {
            for env in same_tu_xlayer(ObuType::MultiFrameHeader) {
                let (id, seq) = mfh_sequence_association(*env)?;
                if id == act.cur_mfh_id { seq_id = Some(seq); break; }
            }
            seq_id = seq_id.or_else(|| retained_mfh(act.cur_mfh_id));
        }
        let Some(seq_id) = seq_id else {
            return Err(unsupported_at("sequence_header_unavailable", key_env.offset, "closed-loop key requires an available sequence header"));
        };
        for env in same_tu_xlayer(ObuType::SequenceHeader) {
            let cid = BitReader::new(env.payload, env.payload_offset()).read_uvlc()
                .map_err(|e| DecodeError::MalformedSource { issue: DecodeSourceIssue::sequence_header_parse(env.offset, "5.4.1", e.to_string()) })?;
            if cid == u32::from(seq_id.get()) { return Ok(Some(*env)); }
        }
        Ok(None)
    };
    fn require_key_ivf_obu_order(obus: &[ObuEnvelope<'_>]) -> Result<()> => {
        let (_, idx) = require_frame_unit(obus, &[ObuType::ClosedLoopKey, ObuType::OpenLoopKey], "missing_key_frame", missing_capability_message!("frame.sequence repeated_key_frame_unit"))?;
        require_inter_frame_units(obus, idx.suffix_end, "unexpected_leading_obu_after_key")
    };
    pub(super) fn require_inter_frame_units(obus: &[ObuEnvelope<'_>], mut idx: usize, reason: &'static str) -> Result<()> => {
        while idx < obus.len() {
            if obus[idx].header.obu_type == ObuType::TemporalDelimiter { idx += 1; }
            idx = skip_frame_prefix_obus(obus, idx);
            let Some(env) = obus.get(idx).copied() else {
                return Err(unsupported_at(reason, obus.last().map_or(ByteOffset::new(0), |e| e.offset), missing_capability_message!("inter.ivf_frame_unit_order")));
            };
            if !is_coded_frame_obu(env.header.obu_type) {
                return Err(unsupported_at(reason, env.offset, missing_capability_message!("obu.order minimal_frame_unit")));
            }
            idx = skip_frame_suffix_obus(obus, idx + 1);
        }
        Ok(())
    };
    pub(super) fn skip_frame_prefix_obus(obus: &[ObuEnvelope<'_>], mut idx: usize) -> usize => {
        while obus.get(idx).is_some_and(is_frame_prefix_obu) { idx += 1; }
        idx
    };
    fn skip_frame_suffix_obus(obus: &[ObuEnvelope<'_>], mut idx: usize) -> usize => {
        while obus.get(idx).is_some_and(is_frame_suffix_obu) { idx += 1; }
        idx
    };
    fn is_frame_prefix_obu(env: &ObuEnvelope<'_>) -> bool => is_pre_sequence_obu(env) || matches!(
        env.header.obu_type,
        ObuType::SequenceHeader | ObuType::ContentInterpretation | ObuType::MultiFrameHeader
        | ObuType::BufferRemovalTiming | ObuType::QuantizationMatrix | ObuType::FilmGrain
    );
    fn is_frame_suffix_obu(env: &ObuEnvelope<'_>) -> bool => env.header.obu_type == ObuType::Padding
        || is_tile_group_continuation(env)
        || matches!(env.header.obu_type, ObuType::MetadataShort | ObuType::MetadataGroup)
            && env.payload.first().is_some_and(|b| b & 0x80 != 0);
    pub(super) fn require_inter_obu_order(obus: &[ObuEnvelope<'_>]) -> Result<()> => {
        let Some(&first) = obus.first() else { return Ok(()) };
        require_obu_type(first, ObuType::TemporalDelimiter, "unexpected_inter_obu_order")?;
        require_inter_frame_units(obus, 1, "unexpected_inter_obu_order")
    };
    pub(super) fn require_leading_frame_unit['a](obus: &[ObuEnvelope<'a>]) -> Result<([ObuEnvelope<'a>; 3], usize)> => {
        validate_tu_multistream_order(obus)?;
        match require_frame_unit(
            obus, &[ObuType::ClosedLoopKey, ObuType::OpenLoopKey, ObuType::RasFrame],
            "missing_random_access_frame", "decode runtime requires a closed-loop key, open-loop key, or RAS random-access frame",
        ) {
            Ok((unit, idx)) => Ok((unit, idx.suffix_end)),
            Err(err) => find_multistream_leading_rap_unit(obus).map_or(Err(err), |found| Ok((found, obus.len()))),
        }
    };
    pub(super) fn find_multistream_leading_rap_unit['a](obus: &[ObuEnvelope<'a>]) -> Option<[ObuEnvelope<'a>; 3]> => {
        let first = *obus.first()?;
        if first.header.obu_type != ObuType::TemporalDelimiter
            || !obus.iter().any(|e| e.header.extended_layer_id == GLOBAL_XLAYER_ID && matches!(e.header.obu_type, ObuType::Msdo | ObuType::LayerConfigurationRecord))
        {
            return None;
        }
        for (idx, seq) in obus.iter().enumerate().skip(1) {
            if seq.header.obu_type != ObuType::SequenceHeader || seq.header.extended_layer_id == GLOBAL_XLAYER_ID { continue; }
            let fidx = skip_frame_prefix_obus(obus, idx + 1);
            if let Some(&frame) = obus.get(fidx)
                && frame.header.extended_layer_id == seq.header.extended_layer_id
                && matches!(frame.header.obu_type, ObuType::ClosedLoopKey | ObuType::OpenLoopKey | ObuType::RasFrame)
            {
                return Some([first, *seq, frame]);
            }
        }
        None
    };
    fn require_frame_unit['a](obus: &[ObuEnvelope<'a>], frames: &[ObuType], reason: &'static str, msg: &'static str) -> Result<([ObuEnvelope<'a>; 3], MinimalFrameUnitIndices)> => {
        let idx = minimal_frame_unit_indices(obus)?;
        let unit = [obus[0], obus[idx.sequence], obus[idx.frame]];
        require_obu_type(unit[0], ObuType::TemporalDelimiter, "missing_temporal_delimiter")?;
        require_obu_type(unit[1], ObuType::SequenceHeader, "missing_sequence_header")?;
        if !frames.contains(&unit[2].header.obu_type) { return Err(unsupported_at(reason, unit[2].offset, msg)); }
        Ok((unit, idx))
    };
    fn is_pre_sequence_obu(env: &ObuEnvelope<'_>) -> bool => matches!(
        env.header.obu_type,
        ObuType::Msdo | ObuType::LayerConfigurationRecord | ObuType::OperatingPointSet | ObuType::AtlasSegment | ObuType::Padding
    ) || matches!(env.header.obu_type, ObuType::MetadataShort | ObuType::MetadataGroup)
        && env.payload.first().is_some_and(|b| b & 0x80 == 0);
    fn minimal_frame_unit_indices(obus: &[ObuEnvelope<'_>]) -> Result<MinimalFrameUnitIndices> => {
        let mut sequence = 1usize;
        while obus.get(sequence).is_some_and(is_pre_sequence_obu) { sequence += 1; }
        let frame = skip_frame_prefix_obus(obus, sequence + 1);
        if frame >= obus.len() {
            return Err(unsupported("unexpected_obu_order", None, "decode runtime requires a leading temporal delimiter, optional operating-point metadata, sequence header, optional film-grain state, and closed-loop-key OBU"));
        }
        Ok(MinimalFrameUnitIndices { sequence, frame, suffix_end: skip_frame_suffix_obus(obus, frame + 1) })
    };
    pub(super) fn frame_suffix['a](obus: &'a [ObuEnvelope<'a>], pos: usize) -> &'a [ObuEnvelope<'a>] => {
        let hdr = obus[pos].header;
        let mut start = pos + 1;
        while obus.get(start).is_some_and(|e| {
            e.header.obu_type == hdr.obu_type
                && e.header.extended_layer_id == hdr.extended_layer_id
                && e.header.embedded_layer_id == hdr.embedded_layer_id
                && e.header.temporal_layer_id == hdr.temporal_layer_id
                && e.payload.first().is_some_and(|b| b & 0x80 == 0)
        }) { start += 1; }
        &obus[start..skip_frame_suffix_obus(obus, start)]
    };
    pub(super) fn require_obu_type(env: ObuEnvelope<'_>, expected: ObuType, reason: &'static str) -> Result<()> =>
        if env.header.obu_type == expected { Ok(()) } else { Err(unsupported_at(reason, env.offset, missing_capability_message!("obu.order minimal_frame_unit"))) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bitstream::byte_stream::{UnitBytes, runtime_obus, unit_obus};
    use crate::{DecodeOptions, ExtendedLayerSelection};
    use splot_core::types::ExtendedLayerId;

    #[test]
    fn skipped_leading_layer_retains_each_global_obu_once() {
        let options = DecodeOptions::default().with_extended_layer_selection(
            ExtendedLayerSelection::Target(ExtendedLayerId::from_bits(3)),
        );
        let filter = ActiveLayerFilter::from_options(&options);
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
        runtime_obus(unit_obus(unit.view()), &mut obus).unwrap();
        assert_eq!(
            skipped_leading_unit(&filter, &mut obus).unwrap(),
            Some((true, true))
        );
        assert_eq!(obus.len(), 2);
        assert_eq!(obus[0].offset, ByteOffset::new(10));
        assert_eq!(obus[1].offset, ByteOffset::new(12));
    }
}
