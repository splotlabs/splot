// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Multistream AV2 Annex B muxer (AV2 v1.0.0 § 5.6, § 5.8.1, § 5.9.3, § 5.10,
//! § 7.3.7, Annex A.4).
//!
//! [`mux_streams`] joins `2..=8` independent Annex B AV2 streams into one
//! multistream Annex B bitstream carrying `OBU_MSDO`, optional global
//! `OBU_LAYER_CONFIGURATION_RECORD` and `OBU_OPERATING_POINT_SET`, and an
//! optional multistream mode-3 `OBU_ATLAS_SEGMENT` for `splot compose`.

use std::collections::BTreeMap;

use splot_core::annexb::{ObuEnvelope, parse_annex_b_obus};
use splot_core::bitio::BitReader;
use splot_core::headers::frame::{
    FrameHeaderParseInput, FrameReferenceStateView, MultistreamDescriptor,
    MultistreamSubStreamInfo, build_msdo, encode_global_lcr_obu, encode_global_ops_obus,
    encode_msdo_obu, encode_multistream_atlas_obu, encode_temporal_delimiter_obu,
    parse_frame_header_core, parse_frame_header_prefix,
};
use splot_core::headers::layer_config_record::LayerConfigurationRecord;
use splot_core::headers::sequence::{
    LcrId, LevelIdx, ProfileIdc, SequenceHeader, SequenceHeaderId, Tier,
};
use splot_core::headers::tile_group::parse_tile_group_prefix;
use splot_core::hls::{MfhId, MultiFrameHeaderRecord};
use splot_core::obu::{ObuHeader, ParsedObu, PayloadStatus};
use splot_core::types::{EmbeddedLayerId, ExtendedLayerId, ObuType, TemporalLayerId};
use splot_core::write::{BitWriter, write_annexb_obu, write_complete_obu, write_obu_payload};

use crate::error::{Error, Result};

/// Global LCR ID emitted when `MuxOptions::layer_records >= 1` (§ 6.8.2: 1..=7).
const GLOBAL_LCR_ID: u8 = 1;

/// One independent Annex B AV2 sub-stream supplied to [`mux_streams`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MuxStream<'a> {
    /// Target `obu_xlayer_id` (`0..=30`, AV2 § 5.2.2) assigned to this stream's
    /// coded extended layer units in the output bitstream.
    pub xlayer: u8,
    /// Length-delimited Annex B AV2 bitstream bytes for this sub-stream.
    pub data: &'a [u8],
}

/// Options controlling the global multistream descriptors emitted by
/// [`mux_streams`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MuxOptions {
    /// Global layer configuration and operating-point records (`0..=2`):
    /// - `0`: `OBU_MSDO` only;
    /// - `1`: `OBU_MSDO` + global `OBU_LAYER_CONFIGURATION_RECORD`;
    /// - `2`: `OBU_MSDO` + global LCR + global `OBU_OPERATING_POINT_SET`.
    pub layer_records: u8,
    /// Emit a global multistream mode-3 (`MULTISTREAM_ATLAS`, § 5.9.3)
    /// `OBU_ATLAS_SEGMENT` placing sub-streams side-by-side horizontally on a
    /// `(sum width, max height)` canvas for `splot compose`.
    pub atlas: bool,
    /// Set `multistream_doh_constraint_flag` (and `lcr_doh_constraint_flag`
    /// when a global LCR is emitted) and verify that every temporal unit shares
    /// one `OrderHintBits` and matching output `OrderHint` values (§ 7.3.7).
    pub doh_constraint: bool,
}

#[derive(Default)]
struct TuDoh {
    order_hint_bits: Option<u8>,
    output_hints: Vec<(u8, Option<u32>)>,
}

struct ParsedSubStream<'a> {
    xlayer: ExtendedLayerId,
    tus: Vec<Vec<ObuEnvelope<'a>>>,
    all_sequences: Vec<SequenceHeader>,
    per_tu_has_seq: Vec<bool>,
    per_tu_dims: Vec<(u32, u32)>,
    per_tu_doh: Vec<TuDoh>,
    local_lcr_ids: u8,
    max_profile: ProfileIdc,
    max_level: LevelIdx,
    max_tier: Tier,
    max_mlayer_id: EmbeddedLayerId,
    max_tlayer_id: TemporalLayerId,
    max_mlayer_count: u8,
    observed_max_tiles: u32,
    observed_max_tile_cols: u32,
    monotonic_output_order: bool,
}

/// Joins `2..=8` independent Annex B AV2 streams into one multistream Annex B
/// bitstream in AV2 § 7.3.7 temporal-unit order.
///
/// Each input stream's OBUs are re-tagged to its target `xlayer` (`0..=30`) and
/// emitted in ascending `xlayer` order per temporal unit. Key-frame temporal
/// units carry `OBU_MSDO`, optional global LCR and OPS OBUs, and an optional
/// multistream mode-3 `OBU_ATLAS_SEGMENT`.
///
/// # Errors
/// Returns [`Error::InvalidMuxLayerRecords`], [`Error::InvalidMuxStreamCount`],
/// [`Error::InvalidExtendedLayer`], [`Error::DuplicateMuxExtendedLayer`],
/// [`Error::MuxTemporalUnitCountMismatch`], [`Error::MuxInputInvalid`], or
/// [`Error::Coding`] if validation or OBU serialization fails.
#[cold]
#[inline(never)]
pub fn mux_streams(streams: &[MuxStream<'_>], options: &MuxOptions) -> Result<Vec<u8>> {
    if options.layer_records > 2 {
        return Err(Error::InvalidMuxLayerRecords {
            value: options.layer_records,
        });
    }
    if !(2..=8).contains(&streams.len()) {
        return Err(Error::InvalidMuxStreamCount {
            count: streams.len(),
        });
    }
    let mut seen_xlayers = 0u32;
    for stream in streams {
        if stream.xlayer > 30 {
            return Err(Error::InvalidExtendedLayer { id: stream.xlayer });
        }
        let bit = 1u32 << stream.xlayer;
        if seen_xlayers & bit != 0 {
            return Err(Error::DuplicateMuxExtendedLayer { id: stream.xlayer });
        }
        seen_xlayers |= bit;
    }

    let mut ordered: Vec<MuxStream<'_>> = streams.to_vec();
    ordered.sort_by_key(|s| s.xlayer);

    let mut parsed = Vec::with_capacity(ordered.len());
    let mut expected_tus: Option<usize> = None;
    for stream in &ordered {
        let sub = parse_sub_stream(stream, *options)?;
        if let Some(expected) = expected_tus {
            if sub.tus.len() != expected {
                return Err(Error::MuxTemporalUnitCountMismatch {
                    xlayer: stream.xlayer,
                    actual: sub.tus.len(),
                    expected,
                });
            }
        } else {
            expected_tus = Some(sub.tus.len());
        }
        parsed.push(sub);
    }

    let monotonic = parsed[0].monotonic_output_order;
    for sub in &parsed[1..] {
        if sub.monotonic_output_order != monotonic {
            return Err(Error::MuxInputInvalid {
                xlayer: sub.xlayer.get(),
                what: "monotonic_output_order_flag disagrees with another sub-stream (§ 6.4.1)"
                    .to_owned(),
            });
        }
    }

    let doh_constraint = options.doh_constraint || !monotonic;
    let tu_count = expected_tus.unwrap_or(0);
    if doh_constraint {
        verify_doh_alignment(&parsed, tu_count)?;
    }

    let desc = build_descriptor(&parsed, doh_constraint);
    let msdo_obu = encode_msdo_obu(&desc).map_err(coding("msdo"))?;
    let global_lcr_obu = if options.layer_records >= 1 {
        Some(
            encode_global_lcr_obu(&desc, GLOBAL_LCR_ID, options.atlas.then_some(0))
                .map_err(coding("global lcr"))?,
        )
    } else {
        None
    };
    let global_ops_obus = if options.layer_records >= 2 {
        encode_global_ops_obus(&desc).map_err(coding("global ops"))?
    } else {
        Vec::new()
    };
    let td_obu = encode_temporal_delimiter_obu().map_err(coding("temporal delimiter"))?;

    let mut out = Vec::new();
    for tu_idx in 0..tu_count {
        out.extend_from_slice(&td_obu);
        let is_key_tu = tu_idx == 0 || parsed.iter().any(|s| s.per_tu_has_seq[tu_idx]);
        if is_key_tu {
            out.extend_from_slice(&msdo_obu);
            if let Some(lcr) = &global_lcr_obu {
                out.extend_from_slice(lcr);
            }
            for ops in &global_ops_obus {
                out.extend_from_slice(ops);
            }
            if options.atlas {
                let mut tu_desc = desc.clone();
                for (slot, sub) in tu_desc.sub_streams.iter_mut().zip(&parsed) {
                    let (w, h) = sub.per_tu_dims[tu_idx];
                    slot.width = w;
                    slot.height = h;
                }
                let atlas_obu =
                    encode_multistream_atlas_obu(&tu_desc).map_err(coding("multistream atlas"))?;
                out.extend_from_slice(&atlas_obu);
            }
        }
        for sub in &parsed {
            write_celu_obus(&mut out, sub, &sub.tus[tu_idx], *options)?;
        }
    }
    Ok(out)
}

#[cold]
#[inline(never)]
fn parse_sub_stream<'a>(
    stream: &MuxStream<'a>,
    options: MuxOptions,
) -> Result<ParsedSubStream<'a>> {
    let xlayer_u8 = stream.xlayer;
    let xlayer = ExtendedLayerId::from_bits(xlayer_u8);
    if stream.data.is_empty() {
        return Err(Error::MuxInputInvalid {
            xlayer: xlayer_u8,
            what: "input bitstream is empty".to_owned(),
        });
    }
    let obus = parse_annex_b_obus(stream.data).map_err(|err| Error::MuxInputInvalid {
        xlayer: xlayer_u8,
        what: format!("invalid Annex B bitstream: {err}"),
    })?;
    if obus.is_empty() || obus[0].header.obu_type != ObuType::TemporalDelimiter {
        return Err(Error::MuxInputInvalid {
            xlayer: xlayer_u8,
            what: "Annex B input must start with OBU_TEMPORAL_DELIMITER".to_owned(),
        });
    }

    let mut tus: Vec<Vec<ObuEnvelope<'a>>> = Vec::new();
    for obu in obus {
        if obu.header.obu_type == ObuType::TemporalDelimiter {
            if !obu.header.extended_layer_id.is_global() {
                return Err(Error::MuxInputInvalid {
                    xlayer: xlayer_u8,
                    what: "OBU_TEMPORAL_DELIMITER must use global extended layer 31".to_owned(),
                });
            }
            tus.push(Vec::new());
            continue;
        }
        if obu.header.obu_type == ObuType::Msdo {
            return Err(Error::MuxInputInvalid {
                xlayer: xlayer_u8,
                what: "sub-stream must not already contain OBU_MSDO".to_owned(),
            });
        }
        if obu.header.extended_layer_id.is_global() && obu.header.obu_type != ObuType::Padding {
            return Err(Error::MuxInputInvalid {
                xlayer: xlayer_u8,
                what: format!(
                    "sub-stream must not contain global OBU {:?}",
                    obu.header.obu_type
                ),
            });
        }
        if let Some(current) = tus.last_mut() {
            current.push(obu);
        }
    }
    if tus.is_empty() || tus.iter().any(Vec::is_empty) {
        return Err(Error::MuxInputInvalid {
            xlayer: xlayer_u8,
            what: "sub-stream contains an empty temporal unit".to_owned(),
        });
    }

    let mut sequences: BTreeMap<u8, SequenceHeader> = BTreeMap::new();
    let mut mfhs: BTreeMap<u32, MultiFrameHeaderRecord> = BTreeMap::new();
    let mut active_seq_id: Option<u8> = None;
    let mut all_sequences = Vec::new();
    let mut per_tu_has_seq = Vec::with_capacity(tus.len());
    let mut per_tu_dims = Vec::with_capacity(tus.len());
    let mut per_tu_doh = Vec::with_capacity(tus.len());
    let mut local_lcr_ids = 0u8;
    let mut max_profile = ProfileIdc::Main420Ip0;
    let mut max_level = LevelIdx::from_bits(0);
    let mut max_tier = Tier::Main;
    let mut max_mlayer_id = EmbeddedLayerId::BASE;
    let mut max_tlayer_id = TemporalLayerId::BASE;
    let mut max_mlayer_count = 1u8;
    let mut observed_max_tiles = 1u32;
    let mut observed_max_tile_cols = 1u32;
    let mut monotonic: Option<bool> = None;
    let mut ref_order_hint_lsbs = [0u32; 8];
    let mut ref_order_hint_valid = [false; 8];

    for (tu_idx, tu) in tus.iter().enumerate() {
        let mut has_seq = false;
        let mut first_picture_in_tu = true;
        let mut tu_doh = TuDoh::default();

        for obu in tu {
            match obu.header.obu_type {
                ObuType::LayerConfigurationRecord => {
                    let parsed = obu.payload_status().map_err(|err| Error::MuxInputInvalid {
                        xlayer: xlayer_u8,
                        what: format!("invalid local LCR OBU: {err}"),
                    })?;
                    let PayloadStatus::Parsed(ParsedObu::LayerConfigurationRecord(record)) = parsed
                    else {
                        return Err(Error::MuxInputInvalid {
                            xlayer: xlayer_u8,
                            what: "failed to parse local LCR OBU".to_owned(),
                        });
                    };
                    let LayerConfigurationRecord::Local(local) = *record else {
                        return Err(Error::MuxInputInvalid {
                            xlayer: xlayer_u8,
                            what: "sub-stream must not contain a global LCR".to_owned(),
                        });
                    };
                    if local.local_id == 0 {
                        return Err(Error::MuxInputInvalid {
                            xlayer: xlayer_u8,
                            what: "local LCR has invalid local_id 0".to_owned(),
                        });
                    }
                    local_lcr_ids |= 1u8 << local.local_id;
                }
                ObuType::SequenceHeader => {
                    let parsed = obu.payload_status().map_err(|err| Error::MuxInputInvalid {
                        xlayer: xlayer_u8,
                        what: format!("invalid sequence header: {err}"),
                    })?;
                    let PayloadStatus::Parsed(ParsedObu::SequenceHeader(seq)) = parsed else {
                        return Err(Error::MuxInputInvalid {
                            xlayer: xlayer_u8,
                            what: "failed to parse sequence header".to_owned(),
                        });
                    };
                    let seq = *seq;
                    if seq.general.single_picture_header_flag {
                        return Err(Error::MuxInputInvalid {
                            xlayer: xlayer_u8,
                            what: "single-picture sequence headers cannot be muxed".to_owned(),
                        });
                    }
                    if seq.general.seq_profile_idc.is_reserved() {
                        return Err(Error::MuxInputInvalid {
                            xlayer: xlayer_u8,
                            what: format!(
                                "reserved seq_profile_idc {}",
                                seq.general.seq_profile_idc.get()
                            ),
                        });
                    }
                    if let Some(prev) = monotonic {
                        if prev != seq.general.monotonic_output_order_flag {
                            return Err(Error::MuxInputInvalid {
                                xlayer: xlayer_u8,
                                what: "sub-stream changes monotonic_output_order_flag across sequences"
                                    .to_owned(),
                            });
                        }
                    } else {
                        monotonic = Some(seq.general.monotonic_output_order_flag);
                    }
                    let lcr_id = seq.general.seq_lcr_id.get();
                    if options.layer_records == 0
                        && lcr_id != 0
                        && (local_lcr_ids & (1u8 << lcr_id)) == 0
                    {
                        return Err(Error::MuxInputInvalid {
                            xlayer: xlayer_u8,
                            what: format!(
                                "sequence header references LCR {lcr_id} without a local LCR"
                            ),
                        });
                    }
                    max_profile = max_profile.max(seq.general.seq_profile_idc);
                    max_level = max_level.max(seq.general.seq_level_idx);
                    max_tier = max_tier.max(seq.general.seq_tier);
                    max_mlayer_id = max_mlayer_id.max(seq.general.max_mlayer_id);
                    max_tlayer_id = max_tlayer_id.max(seq.general.max_tlayer_id);
                    max_mlayer_count = max_mlayer_count.max(seq.general.seq_max_mlayer_count.get());
                    let id = seq.general.seq_header_id.get();
                    active_seq_id.get_or_insert(id);
                    all_sequences.push(seq.clone());
                    sequences.insert(id, seq);
                    has_seq = true;
                }
                ObuType::MultiFrameHeader => {
                    if let Ok(PayloadStatus::Parsed(ParsedObu::MultiFrameHeader(mfh))) =
                        obu.payload_status()
                        && let Some(mfh_seq_header_id) =
                            SequenceHeaderId::try_new(mfh.mfh_seq_header_id)
                    {
                        let Some(raw_id) = u32::try_from(mfh.mfh_id()).ok() else {
                            continue;
                        };
                        let mfh_id = MfhId::from_raw(raw_id);
                        if mfh_id.in_range() {
                            mfhs.insert(
                                mfh_id.get(),
                                MultiFrameHeaderRecord {
                                    mfh_id,
                                    mfh_seq_header_id,
                                    mfh_tlayer_id: obu.header.temporal_layer_id,
                                    mfh_mlayer_id: obu.header.embedded_layer_id,
                                    mfh_frame_size: mfh.mfh_frame_size,
                                    mfh_seg_info_present_flag: mfh.mfh_seg_info_present_flag,
                                    mfh_ext_seg_flag: mfh.mfh_ext_seg_flag,
                                    mfh_allow_seg_info_change: mfh.mfh_allow_seg_info_change,
                                    mfh_segment_info: mfh.segment_info,
                                    mfh_deblocking_filter_update: mfh.mfh_deblocking_filter_update,
                                    mfh_apply_deblocking_filter: mfh.mfh_apply_deblocking_filter,
                                    offset: obu.offset,
                                },
                            );
                        }
                    }
                }
                obu_type if is_frame_bearing(obu_type) => {
                    inspect_frame_obu(
                        obu,
                        first_picture_in_tu,
                        &sequences,
                        &mfhs,
                        &mut active_seq_id,
                        &mut ref_order_hint_lsbs,
                        &mut ref_order_hint_valid,
                        &mut observed_max_tiles,
                        &mut observed_max_tile_cols,
                        &mut tu_doh,
                    );
                    if obu_type.is_tile_group() {
                        if is_first_tile_group(obu) {
                            first_picture_in_tu = false;
                        }
                    } else {
                        first_picture_in_tu = false;
                    }
                }
                _ => {}
            }
        }

        if tu_idx == 0 && !has_seq {
            return Err(Error::MuxInputInvalid {
                xlayer: xlayer_u8,
                what: "first temporal unit must contain OBU_SEQUENCE_HEADER".to_owned(),
            });
        }
        let active = active_seq_id
            .and_then(|id| sequences.get(&id))
            .ok_or_else(|| Error::MuxInputInvalid {
                xlayer: xlayer_u8,
                what: "no active sequence header".to_owned(),
            })?;
        per_tu_has_seq.push(has_seq);
        per_tu_dims.push((
            active.general.max_frame_width.get(),
            active.general.max_frame_height.get(),
        ));
        per_tu_doh.push(tu_doh);
    }

    Ok(ParsedSubStream {
        xlayer,
        tus,
        all_sequences,
        per_tu_has_seq,
        per_tu_dims,
        per_tu_doh,
        local_lcr_ids,
        max_profile,
        max_level,
        max_tier,
        max_mlayer_id,
        max_tlayer_id,
        max_mlayer_count,
        observed_max_tiles,
        observed_max_tile_cols,
        monotonic_output_order: monotonic.unwrap_or(true),
    })
}

#[cold]
#[inline(never)]
#[expect(
    clippy::too_many_arguments,
    reason = "single-pass frame header inspection updates stream state without extra wrappers"
)]
fn inspect_frame_obu(
    obu: &ObuEnvelope<'_>,
    first_picture_in_tu: bool,
    sequences: &BTreeMap<u8, SequenceHeader>,
    mfhs: &BTreeMap<u32, MultiFrameHeaderRecord>,
    active_seq_id: &mut Option<u8>,
    ref_order_hint_lsbs: &mut [u32; 8],
    ref_order_hint_valid: &mut [bool; 8],
    observed_max_tiles: &mut u32,
    observed_max_tile_cols: &mut u32,
    tu_doh: &mut TuDoh,
) {
    let obu_type = obu.header.obu_type;
    let mut prefix_reader = BitReader::new(obu.payload, obu.payload_offset());
    let prefix = if obu_type.is_tile_group() {
        parse_tile_group_prefix(&mut prefix_reader, obu_type, Some(first_picture_in_tu))
            .ok()
            .and_then(|tg| tg.frame_header)
    } else {
        parse_frame_header_prefix(&mut prefix_reader, obu_type, Some(first_picture_in_tu)).ok()
    };
    let Some(prefix) = prefix else {
        return;
    };
    let mfh_record = (!prefix.cur_mfh_id.is_zero())
        .then(|| mfhs.get(&prefix.cur_mfh_id.get()))
        .flatten();
    let seq_id = if prefix.cur_mfh_id.is_zero() {
        prefix
            .referenced_sequence_header_id
            .map(SequenceHeaderId::get)
            .or(*active_seq_id)
    } else {
        mfh_record
            .map(|rec| rec.mfh_seq_header_id.get())
            .or(*active_seq_id)
    };
    let Some(seq_id) = seq_id else {
        return;
    };
    let Some(seq) = sequences.get(&seq_id) else {
        return;
    };
    *active_seq_id = Some(seq_id);

    let mut reader = BitReader::new(obu.payload, obu.payload_offset());
    if obu_type.is_tile_group() && reader.read_bit().ok() != Some(1) {
        return;
    }
    let input = FrameHeaderParseInput {
        obu_type,
        obu_mlayer_id: obu.header.embedded_layer_id,
        obu_tlayer_id: obu.header.temporal_layer_id,
        first_picture_in_tu,
        active_sequence: Some(seq),
        mfh_record,
        reference_state: FrameReferenceStateView::unknown(),
    };
    let Ok(core) = parse_frame_header_core(&mut reader, &input) else {
        return;
    };

    if let Some(tile_info) = core.tile_info.as_ref() {
        *observed_max_tile_cols = (*observed_max_tile_cols).max(tile_info.tile_cols);
        *observed_max_tiles =
            (*observed_max_tiles).max(tile_info.tile_cols.saturating_mul(tile_info.tile_rows));
    }

    let oh_bits = seq.inter.as_ref().map_or(0, |inter| inter.order_hint_bits);
    tu_doh.order_hint_bits.get_or_insert(oh_bits);

    if matches!(obu_type, ObuType::LeadingSef | ObuType::RegularSef) {
        let hint = if oh_bits == 0 {
            Some(0)
        } else {
            core.frame_to_show_map_idx
                .and_then(|idx| usize::try_from(idx).ok())
                .filter(|&idx| idx < 8 && ref_order_hint_valid[idx])
                .map(|idx| ref_order_hint_lsbs[idx])
        };
        tu_doh.output_hints.push((oh_bits, hint));
        return;
    }

    if let Some(hint) = core.order_hint_lsb {
        let refresh = if obu_type == ObuType::ClosedLoopKey {
            0xFFu32
        } else {
            core.refresh_frame_flags.unwrap_or(0)
        };
        for slot in 0..8usize {
            if refresh & (1u32 << slot) != 0 {
                ref_order_hint_lsbs[slot] = hint;
                ref_order_hint_valid[slot] = true;
            }
        }
    }

    let is_output = if obu_type == ObuType::BridgeFrame {
        false
    } else {
        matches!(
            (core.immediate_output_frame, core.implicit_output_frame),
            (Some(true), _) | (_, Some(true))
        )
    };
    if is_output {
        let hint = if oh_bits == 0 {
            Some(0)
        } else {
            core.order_hint_lsb
        };
        tu_doh.output_hints.push((oh_bits, hint));
    }
}

#[cold]
#[inline(never)]
fn verify_doh_alignment(streams: &[ParsedSubStream<'_>], tu_count: usize) -> Result<()> {
    for tu_idx in 0..tu_count {
        let mut expected_bits: Option<u8> = None;
        let mut expected_hint: Option<u32> = None;
        for sub in streams {
            let doh = &sub.per_tu_doh[tu_idx];
            if let Some(bits) = doh.order_hint_bits {
                if let Some(first) = expected_bits {
                    if first != bits {
                        return Err(Error::MuxInputInvalid {
                            xlayer: sub.xlayer.get(),
                            what: format!(
                                "DOH constraint mismatch in temporal unit {tu_idx}: OrderHintBits {bits} != {first}"
                            ),
                        });
                    }
                } else {
                    expected_bits = Some(bits);
                }
            }
            for &(bits, hint) in &doh.output_hints {
                if let Some(first) = expected_bits
                    && first != bits
                {
                    return Err(Error::MuxInputInvalid {
                        xlayer: sub.xlayer.get(),
                        what: format!(
                            "DOH constraint mismatch in temporal unit {tu_idx}: OrderHintBits {bits} != {first}"
                        ),
                    });
                }
                if let Some(hint) = hint {
                    if let Some(first_hint) = expected_hint {
                        if first_hint != hint {
                            return Err(Error::MuxInputInvalid {
                                xlayer: sub.xlayer.get(),
                                what: format!(
                                    "DOH constraint mismatch in temporal unit {tu_idx}: OrderHint {hint} != {first_hint}"
                                ),
                            });
                        }
                    } else {
                        expected_hint = Some(hint);
                    }
                }
            }
        }
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn build_descriptor(
    streams: &[ParsedSubStream<'_>],
    doh_constraint: bool,
) -> MultistreamDescriptor {
    let mut has_422_profile = false;
    let mut has_444_profile = false;
    let mut has_embedded = false;
    let mut max_profile_raw = 0u8;
    let mut max_level_raw = 0u8;
    let mut any_max_params = false;
    let mut tier = Tier::Main;

    let mut sub_streams = Vec::with_capacity(streams.len());
    for sub in streams {
        let p = sub.max_profile.get();
        if p == 3 {
            has_422_profile = true;
        } else if p == 4 {
            has_444_profile = true;
        }
        if sub.max_mlayer_id.get() > 0 {
            has_embedded = true;
        }
        max_profile_raw = max_profile_raw.max(p);
        if sub.max_level.get() == 31 {
            any_max_params = true;
        } else {
            max_level_raw = max_level_raw.max(sub.max_level.get());
        }
        if sub.max_tier == Tier::High {
            tier = Tier::High;
        }
        let (width, height) = sub.per_tu_dims[0];
        sub_streams.push(MultistreamSubStreamInfo {
            xlayer: sub.xlayer,
            max_profile: sub.max_profile,
            max_level: sub.max_level,
            max_tier: sub.max_tier,
            max_mlayer_id: sub.max_mlayer_id,
            max_tlayer_id: sub.max_tlayer_id,
            max_mlayer_count: sub.max_mlayer_count.clamp(1, 7),
            width,
            height,
        });
    }

    let profile_idc = if max_profile_raw == 31 || (has_422_profile && has_444_profile) {
        ProfileIdc::Configurable
    } else if has_embedded {
        if max_profile_raw <= 2 {
            ProfileIdc::Main420Ip2
        } else {
            ProfileIdc::Configurable
        }
    } else {
        ProfileIdc::from_bits(max_profile_raw)
    };

    let mut desc = MultistreamDescriptor {
        profile_idc,
        level_idx: LevelIdx::from_bits(31),
        tier,
        doh_constraint,
        sub_streams,
    };

    if !any_max_params {
        let start = if tier == Tier::High {
            max_level_raw.max(4)
        } else {
            max_level_raw
        };
        for cand in start..=21 {
            desc.level_idx = LevelIdx::from_bits(cand);
            if msdo_level_fits(&desc, streams) {
                return desc;
            }
        }
        desc.level_idx = LevelIdx::from_bits(31);
    }
    desc
}

#[cold]
#[inline(never)]
fn msdo_level_fits(desc: &MultistreamDescriptor, streams: &[ParsedSubStream<'_>]) -> bool {
    let Ok(msdo) = build_msdo(desc) else {
        return false;
    };
    for sub in streams {
        for seq in &sub.all_sequences {
            let level = seq.general.seq_level_idx.get();
            let Some(alloc) = msdo.frame_level_limits(level, sub.xlayer) else {
                return false;
            };
            let w = seq.general.max_frame_width.get();
            let h = seq.general.max_frame_height.get();
            if w > alloc.max_width
                || h > alloc.max_height
                || u64::from(w) * u64::from(h) > alloc.max_pic_size
                || alloc.excess_ref_frames(seq, None).is_some()
                || sub.observed_max_tiles > alloc.max_tiles
                || sub.observed_max_tile_cols > alloc.max_tile_cols
            {
                return false;
            }
        }
    }
    true
}

#[cold]
#[inline(never)]
fn write_celu_obus(
    out: &mut Vec<u8>,
    sub: &ParsedSubStream<'_>,
    obus: &[ObuEnvelope<'_>],
    options: MuxOptions,
) -> Result<()> {
    let xlayer = sub.xlayer;
    let mut writer = BitWriter::new();
    for obu in obus {
        let has_header_extension = xlayer.get() > 0 || obu.header.embedded_layer_id.get() > 0;
        let header = ObuHeader {
            has_header_extension,
            obu_type: obu.header.obu_type,
            temporal_layer_id: obu.header.temporal_layer_id,
            embedded_layer_id: obu.header.embedded_layer_id,
            extended_layer_id: xlayer,
            header_size_bytes: if has_header_extension { 2 } else { 1 },
        };
        match obu.header.obu_type {
            ObuType::SequenceHeader if options.layer_records >= 1 => {
                let PayloadStatus::Parsed(ParsedObu::SequenceHeader(mut seq)) =
                    obu.payload_status().map_err(|err| Error::MuxInputInvalid {
                        xlayer: xlayer.get(),
                        what: format!("invalid sequence header: {err}"),
                    })?
                else {
                    return Err(Error::MuxInputInvalid {
                        xlayer: xlayer.get(),
                        what: "failed to parse sequence header".to_owned(),
                    });
                };
                let lcr_id = seq.general.seq_lcr_id.get();
                if lcr_id == 0 || (sub.local_lcr_ids & (1u8 << lcr_id)) == 0 {
                    seq.general.seq_lcr_id = LcrId::from_bits(GLOBAL_LCR_ID);
                }
                let mut payload = BitWriter::new();
                write_obu_payload(
                    &mut payload,
                    &ParsedObu::SequenceHeader(seq),
                    ObuType::SequenceHeader.is_extensible_obu(),
                    &[],
                )
                .map_err(coding("sequence header rewrite"))?;
                write_annexb_obu(&mut writer, &header, &payload.into_bytes())
                    .map_err(coding("sequence header framing"))?;
            }
            ObuType::LayerConfigurationRecord => {
                let PayloadStatus::Parsed(ParsedObu::LayerConfigurationRecord(mut record)) =
                    obu.payload_status().map_err(|err| Error::MuxInputInvalid {
                        xlayer: xlayer.get(),
                        what: format!("invalid local LCR: {err}"),
                    })?
                else {
                    return Err(Error::MuxInputInvalid {
                        xlayer: xlayer.get(),
                        what: "failed to parse local LCR".to_owned(),
                    });
                };
                if let LayerConfigurationRecord::Local(local) = &mut *record {
                    local.xlayer_id = xlayer.get();
                    local.global_id = if options.layer_records >= 1 {
                        GLOBAL_LCR_ID
                    } else {
                        0
                    };
                    if let Some(ptl) = &mut local.seq_ptl_info {
                        ptl.xlayer_id = xlayer.get();
                    }
                }
                let mut full = BitWriter::new();
                write_complete_obu(
                    &mut full,
                    &header,
                    &ParsedObu::LayerConfigurationRecord(record),
                    &[],
                )
                .map_err(coding("local lcr rewrite"))?;
                let full_bytes = full.into_bytes();
                let len = u32::try_from(full_bytes.len()).map_err(|_| Error::MuxInputInvalid {
                    xlayer: xlayer.get(),
                    what: "rewritten local LCR exceeds u32::MAX bytes".to_owned(),
                })?;
                writer.write_leb128(len).map_err(coding("local lcr size"))?;
                writer
                    .write_le(&full_bytes)
                    .map_err(coding("local lcr bytes"))?;
            }
            _ => {
                write_annexb_obu(&mut writer, &header, obu.payload)
                    .map_err(coding("celu obu framing"))?;
            }
        }
    }
    out.extend_from_slice(&writer.into_bytes());
    Ok(())
}

const fn is_frame_bearing(obu_type: ObuType) -> bool {
    obu_type.is_tile_group()
        || matches!(
            obu_type,
            ObuType::LeadingSef
                | ObuType::RegularSef
                | ObuType::LeadingTip
                | ObuType::RegularTip
                | ObuType::BridgeFrame
        )
}

#[cold]
#[inline(never)]
fn is_first_tile_group(obu: &ObuEnvelope<'_>) -> bool {
    let mut reader = BitReader::new(obu.payload, obu.payload_offset());
    reader.read_bit().ok() == Some(1)
}

fn coding<E: std::error::Error + Send + Sync + 'static>(
    stage: &'static str,
) -> impl FnOnce(E) -> Error {
    move |source| Error::Coding {
        stage,
        source: Box::new(source),
    }
}

#[cfg(test)]
#[path = "mux_tests.rs"]
mod tests;
