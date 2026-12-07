// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Multistream AV2 Annex B muxer (AV2 v1.0.0 § 5.6, § 5.8.1, § 5.9.3, § 5.10,
//! § 7.3.7, Annex A.4).
//!
//! [`mux_streams`] joins `2..=8` independent Annex B AV2 streams into one
//! multistream Annex B bitstream carrying `OBU_MSDO`, optional global
//! `OBU_LAYER_CONFIGURATION_RECORD` and `OBU_OPERATING_POINT_SET`, and an
//! optional multistream mode-3 `OBU_ATLAS_SEGMENT` for `splot compose`.
//! AV2 § 5.6 syntax encodes `num_streams_minus_2` in 3 bits (`2..=9`); AV2 § 6.6
//! conformance restricts conforming decoders to `2..=4` streams. Independent
//! inputs must carry single-layer coded extended layer units without global
//! prefix metadata or pre-existing global descriptors.

use crate::headers::{
    MultistreamDescriptor, MultistreamSubStreamInfo, build_msdo, encode_global_lcr_obu,
    encode_global_ops_obus, encode_msdo_obu, encode_multistream_atlas_obu,
    encode_temporal_delimiter_obu,
};
use splot_core::annexb::{ObuEnvelope, parse_annex_b_obus};
use splot_core::bitio::BitReader;
use splot_core::headers::content_interpretation::{ColorPrimariesTriple, DerivedColorInfo};
use splot_core::headers::frame::{
    FrameHeaderParseInput, FrameHeaderParseStatus, FrameType, RefSlotFacts, ReferenceHeaderState,
    SefTrailingBits, parse_frame_header_core, parse_frame_header_prefix,
};
use splot_core::headers::layer_config_record::LayerConfigurationRecord;
use splot_core::headers::sequence::{
    BitDepthIdc, ChromaFormatIdc, LcrId, LevelIdx, MAX_REF_FRAMES, MAX_SEQ_NUM, ProfileIdc,
    SequenceHeader, SequenceHeaderId, Tier, TimingInfo,
};
use splot_core::headers::tile_group::parse_tile_group_prefix;
use splot_core::hls::{MAX_MFH_NUM, MfhId, MultiFrameHeaderRecord};
use splot_core::level::level_rate_limits;
use splot_core::obu::{ObuHeader, ParsedObu, PayloadStatus};
use splot_core::types::{EmbeddedLayerId, ExtendedLayerId, ObuType, TemporalLayerId};
use splot_core::write::{BitWriter, write_annexb_obu, write_complete_obu, write_obu_payload};

use crate::error::{Error, Result, coding};

const SEQ_SLOTS: usize = MAX_SEQ_NUM as usize;
const MFH_SLOTS: usize = MAX_MFH_NUM as usize;
const REF_SLOTS: usize = MAX_REF_FRAMES;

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
    /// one `OrderHintBits` and matching full output `OrderHint` values (§ 7.3.7).
    pub doh_constraint: bool,
}

#[derive(Default)]
struct TuDoh {
    order_hint_bits: Option<u8>,
    output_hints: Vec<(u8, Option<u32>)>,
}

struct ParsedSubStream<'a> {
    xlayer: ExtendedLayerId,
    obus: Vec<ObuEnvelope<'a>>,
    tu_ranges: Vec<(usize, usize)>,
    all_sequences: Vec<SequenceHeader>,
    per_tu_has_rap: Vec<bool>,
    per_tu_dims: Vec<(u32, u32)>,
    per_tu_doh: Vec<TuDoh>,
    used_local_lcr_ids: u8,
    needs_direct_global_lcr: bool,
    per_tu_timing: Vec<Option<TimingInfo>>,
    max_display_rate: Option<u64>,
    max_profile: ProfileIdc,
    max_level: LevelIdx,
    max_tier: Tier,
    max_mlayer_id: EmbeddedLayerId,
    max_tlayer_id: TemporalLayerId,
    max_mlayer_count: u8,
    observed_max_tiles: u32,
    observed_max_tile_cols: u32,
    monotonic_output_order: bool,
    atlas_format: Option<(BitDepthIdc, ChromaFormatIdc)>,
}

#[cold]
#[inline(never)]
fn mux_err(xlayer: u8, what: &str) -> Error {
    Error::MuxInputInvalid {
        xlayer,
        what: what.to_owned(),
    }
}

/// Joins `2..=8` independent Annex B AV2 streams into one multistream Annex B
/// bitstream in AV2 § 7.3.7 temporal-unit order.
///
/// Each input stream's OBUs are re-tagged to its target `xlayer` (`0..=30`) and
/// emitted in ascending `xlayer` order per temporal unit. Key-frame temporal
/// units carry `OBU_MSDO`, optional global LCR and OPS OBUs, and an optional
/// multistream mode-3 `OBU_ATLAS_SEGMENT`. Note that AV2 § 6.6 restricts
/// conforming MSDO streams to `2..=4` streams; `5..=8` streams exercise the
/// wider 3-bit `num_streams_minus_2` syntax of § 5.6. Sub-streams must not
/// contain global OBUs (including global prefix `OBU_METADATA_SHORT` or
/// `OBU_METADATA_GROUP`) other than `OBU_TEMPORAL_DELIMITER` and `OBU_PADDING`.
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
            if sub.tu_ranges.len() != expected {
                return Err(Error::MuxTemporalUnitCountMismatch {
                    xlayer: stream.xlayer,
                    actual: sub.tu_ranges.len(),
                    expected,
                });
            }
        } else {
            expected_tus = Some(sub.tu_ranges.len());
        }
        parsed.push(sub);
    }

    let monotonic = parsed[0].monotonic_output_order;
    for sub in &parsed[1..] {
        if sub.monotonic_output_order != monotonic {
            return Err(mux_err(
                sub.xlayer.get(),
                "monotonic_output_order_flag disagrees with another sub-stream (§ 6.4.1)",
            ));
        }
    }

    let tu_count = expected_tus.unwrap_or(0);
    verify_output_times(&parsed, tu_count)?;

    if options.atlas {
        let expected_fmt = parsed[0].atlas_format;
        for sub in &parsed[1..] {
            if sub.atlas_format != expected_fmt {
                return Err(mux_err(
                    sub.xlayer.get(),
                    "atlas composition requires matching bit depth and chroma format across sub-streams",
                ));
            }
        }
    }

    let global_lcr_id = if options.layer_records >= 1 {
        let used_local_ids = parsed
            .iter()
            .fold(0u8, |mask, sub| mask | sub.used_local_lcr_ids);
        let any_direct = parsed.iter().any(|sub| sub.needs_direct_global_lcr);
        if let Some(free_id) = (1u8..=7).find(|&id| used_local_ids & (1u8 << id) == 0) {
            free_id
        } else if !any_direct {
            1
        } else {
            return Err(mux_err(
                parsed[0].xlayer.get(),
                "all local LCR IDs 1..=7 are occupied, leaving no non-shadowed global LCR ID",
            ));
        }
    } else {
        1
    };

    let doh_constraint = options.doh_constraint || !monotonic;
    if doh_constraint {
        verify_doh_alignment(&parsed, tu_count)?;
    }

    let mut desc = build_descriptor(&parsed, doh_constraint);
    let msdo_obu = encode_msdo_obu(&desc).map_err(coding("msdo"))?;
    let global_lcr_obu = if options.layer_records >= 1 {
        Some(
            encode_global_lcr_obu(&desc, global_lcr_id, options.atlas.then_some(0))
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

    let mut seen_local_lcrs = vec![0u8; parsed.len()];
    let mut out = Vec::new();
    for tu_idx in 0..tu_count {
        out.extend_from_slice(&td_obu);
        let is_key_tu = tu_idx == 0 || parsed.iter().any(|s| s.per_tu_has_rap[tu_idx]);
        if is_key_tu {
            out.extend_from_slice(&msdo_obu);
            if let Some(lcr) = &global_lcr_obu {
                out.extend_from_slice(lcr);
            }
            for ops in &global_ops_obus {
                out.extend_from_slice(ops);
            }
            if options.atlas {
                for (slot, sub) in desc.sub_streams.iter_mut().zip(&parsed) {
                    let (w, h) = sub.per_tu_dims[tu_idx];
                    slot.width = w;
                    slot.height = h;
                }
                let atlas_obu =
                    encode_multistream_atlas_obu(&desc).map_err(coding("multistream atlas"))?;
                out.extend_from_slice(&atlas_obu);
            }
        }
        for (sub, seen_lcr) in parsed.iter().zip(&mut seen_local_lcrs) {
            let (start, end) = sub.tu_ranges[tu_idx];
            write_celu_obus(
                &mut out,
                sub.xlayer,
                &sub.obus[start..end],
                seen_lcr,
                global_lcr_id,
                *options,
            )?;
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
        return Err(mux_err(xlayer_u8, "input bitstream is empty"));
    }
    let raw_obus = parse_annex_b_obus(stream.data).map_err(|err| Error::MuxInputInvalid {
        xlayer: xlayer_u8,
        what: format!("invalid Annex B bitstream: {err}"),
    })?;
    if raw_obus.is_empty() || raw_obus[0].header.obu_type != ObuType::TemporalDelimiter {
        return Err(mux_err(
            xlayer_u8,
            "Annex B input must start with OBU_TEMPORAL_DELIMITER",
        ));
    }

    let mut obus: Vec<ObuEnvelope<'a>> = Vec::with_capacity(raw_obus.len());
    let mut tu_ranges: Vec<(usize, usize)> = Vec::new();
    let mut current_start: Option<usize> = None;
    let mut source_xlayer: Option<u8> = None;

    for obu in raw_obus {
        if obu.header.obu_type == ObuType::TemporalDelimiter {
            if !obu.header.extended_layer_id.is_global() {
                return Err(mux_err(
                    xlayer_u8,
                    "OBU_TEMPORAL_DELIMITER must use global extended layer 31",
                ));
            }
            if let Some(start) = current_start {
                if start == obus.len() {
                    return Err(mux_err(
                        xlayer_u8,
                        "sub-stream contains an empty temporal unit",
                    ));
                }
                tu_ranges.push((start, obus.len()));
            }
            current_start = Some(obus.len());
            continue;
        }
        if obu.header.obu_type == ObuType::Msdo {
            return Err(mux_err(
                xlayer_u8,
                "sub-stream must not already contain OBU_MSDO",
            ));
        }
        if obu.header.extended_layer_id.is_global() {
            if obu.header.obu_type != ObuType::Padding {
                return Err(Error::MuxInputInvalid {
                    xlayer: xlayer_u8,
                    what: format!(
                        "unsupported global OBU {:?} in sub-stream (global prefix metadata and global descriptors cannot be remapped into a sub-stream)",
                        obu.header.obu_type
                    ),
                });
            }
        } else {
            let src_id = obu.header.extended_layer_id.get();
            if let Some(prev) = source_xlayer {
                if prev != src_id {
                    return Err(Error::MuxInputInvalid {
                        xlayer: xlayer_u8,
                        what: format!(
                            "sub-stream mixes distinct source extended layers ({prev} and {src_id})"
                        ),
                    });
                }
            } else {
                source_xlayer = Some(src_id);
            }
        }
        obus.push(obu);
    }
    if let Some(start) = current_start {
        if start == obus.len() {
            return Err(mux_err(
                xlayer_u8,
                "sub-stream contains an empty temporal unit",
            ));
        }
        tu_ranges.push((start, obus.len()));
    }
    if tu_ranges.is_empty() {
        return Err(mux_err(xlayer_u8, "sub-stream contains no temporal units"));
    }

    let mut sequences: Box<[Option<SequenceHeader>; SEQ_SLOTS]> =
        Box::new(core::array::from_fn(|_| None));
    let mut mfhs: Box<[Option<MultiFrameHeaderRecord>; MFH_SLOTS]> =
        Box::new(core::array::from_fn(|_| None));
    let mut active_seq_id: Option<usize> = None;
    let mut all_sequences = Vec::new();
    let mut per_tu_has_rap = Vec::with_capacity(tu_ranges.len());
    let mut per_tu_dims = Vec::with_capacity(tu_ranges.len());
    let mut per_tu_doh = Vec::with_capacity(tu_ranges.len());
    let mut per_tu_timing = Vec::with_capacity(tu_ranges.len());
    let mut local_lcr_ids = 0u8;
    let mut needs_direct_global_lcr = false;
    let mut active_ci: [Option<Option<TimingInfo>>; 8] = [None; 8];
    let mut max_display_rate: Option<u64> = None;
    let mut display_rate_unresolved = false;
    let mut max_profile = ProfileIdc::Main420Ip0;
    let mut max_level = LevelIdx::from_bits(0);
    let mut max_tier = Tier::Main;
    let mut max_mlayer_id = EmbeddedLayerId::BASE;
    let mut max_tlayer_id = TemporalLayerId::BASE;
    let mut max_mlayer_count = 1u8;
    let mut observed_max_tiles = 1u32;
    let mut observed_max_tile_cols = 1u32;
    let mut monotonic: Option<bool> = None;
    let mut atlas_format: Option<(BitDepthIdc, ChromaFormatIdc)> = None;
    let mut ref_order = ReferenceHeaderState::empty(REF_SLOTS);

    for (tu_idx, &(start, end)) in tu_ranges.iter().enumerate() {
        let mut has_seq = false;
        let mut has_rap = false;
        let mut first_picture_in_tu = true;
        let mut tu_doh = TuDoh::default();
        let mut tu_frame_dims: Option<(u32, u32)> = None;
        let mut tu_mlayer = 0usize;

        for obu in &obus[start..end] {
            if matches!(
                obu.header.obu_type,
                ObuType::ClosedLoopKey | ObuType::OpenLoopKey
            ) {
                active_ci = [None; 8];
                has_rap = true;
            } else if obu.header.obu_type == ObuType::RasFrame {
                has_rap = true;
            }
        }

        for obu in &obus[start..end] {
            match obu.header.obu_type {
                ObuType::LayerConfigurationRecord => {
                    let parsed = obu.payload_status().map_err(|err| Error::MuxInputInvalid {
                        xlayer: xlayer_u8,
                        what: format!("invalid local LCR OBU: {err}"),
                    })?;
                    let PayloadStatus::Parsed(ParsedObu::LayerConfigurationRecord(record)) = parsed
                    else {
                        return Err(mux_err(xlayer_u8, "failed to parse local LCR OBU"));
                    };
                    let LayerConfigurationRecord::Local(local) = *record else {
                        return Err(mux_err(
                            xlayer_u8,
                            "sub-stream must not contain a global LCR",
                        ));
                    };
                    if local.local_id == 0 {
                        return Err(mux_err(xlayer_u8, "local LCR has invalid local_id 0"));
                    }
                    local_lcr_ids |= 1u8 << local.local_id;
                }
                ObuType::SequenceHeader => {
                    let parsed = obu.payload_status().map_err(|err| Error::MuxInputInvalid {
                        xlayer: xlayer_u8,
                        what: format!("invalid sequence header: {err}"),
                    })?;
                    let PayloadStatus::Parsed(ParsedObu::SequenceHeader(seq)) = parsed else {
                        return Err(mux_err(xlayer_u8, "failed to parse sequence header"));
                    };
                    let seq = *seq;
                    if seq.general.single_picture_header_flag {
                        return Err(mux_err(
                            xlayer_u8,
                            "single-picture sequence headers cannot be muxed",
                        ));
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
                    if options.atlas {
                        if seq.general.chroma_format_idc.is_monochrome() {
                            return Err(mux_err(
                                xlayer_u8,
                                "monochrome streams cannot be composed with --atlas",
                            ));
                        }
                        let fmt = (seq.general.bit_depth_idc, seq.general.chroma_format_idc);
                        if let Some(prev) = atlas_format {
                            if prev != fmt {
                                return Err(mux_err(
                                    xlayer_u8,
                                    "sub-stream changes bit depth or chroma format with --atlas",
                                ));
                            }
                        } else {
                            atlas_format = Some(fmt);
                        }
                    }
                    if let Some(prev) = monotonic {
                        if prev != seq.general.monotonic_output_order_flag {
                            return Err(mux_err(
                                xlayer_u8,
                                "sub-stream changes monotonic_output_order_flag across sequences",
                            ));
                        }
                    } else {
                        monotonic = Some(seq.general.monotonic_output_order_flag);
                    }
                    let lcr_id = seq.general.seq_lcr_id.get();
                    if lcr_id == 0 || (local_lcr_ids & (1u8 << lcr_id)) == 0 {
                        if options.layer_records == 0 && lcr_id != 0 {
                            return Err(Error::MuxInputInvalid {
                                xlayer: xlayer_u8,
                                what: format!(
                                    "sequence header references LCR {lcr_id} without an available local LCR"
                                ),
                            });
                        }
                        needs_direct_global_lcr = true;
                    }
                    max_profile = max_profile.max(seq.general.seq_profile_idc);
                    max_level = max_level.max(seq.general.seq_level_idx);
                    max_tier = max_tier.max(seq.general.seq_tier);
                    max_mlayer_id = max_mlayer_id.max(seq.general.max_mlayer_id);
                    max_tlayer_id = max_tlayer_id.max(seq.general.max_tlayer_id);
                    max_mlayer_count = max_mlayer_count.max(seq.general.seq_max_mlayer_count.get());
                    let id = usize::from(seq.general.seq_header_id.get());
                    active_seq_id.get_or_insert(id);
                    all_sequences.push(seq.clone());
                    sequences[id] = Some(seq);
                    has_seq = true;
                }
                ObuType::ContentInterpretation => {
                    let parsed = obu.payload_status().map_err(|err| Error::MuxInputInvalid {
                        xlayer: xlayer_u8,
                        what: format!("invalid content interpretation OBU: {err}"),
                    })?;
                    if let PayloadStatus::Parsed(ParsedObu::ContentInterpretation(ci)) = parsed {
                        active_ci[usize::from(obu.header.embedded_layer_id.get())] =
                            Some(ci.timing_info);
                        if options.atlas && !is_atlas_compatible_color(ci.derived_color()) {
                            return Err(mux_err(
                                xlayer_u8,
                                "atlas composition requires limited-range unspecified or BT.709 color metadata",
                            ));
                        }
                    }
                }
                ObuType::MultiFrameHeader => {
                    let parsed = obu.payload_status().map_err(|err| Error::MuxInputInvalid {
                        xlayer: xlayer_u8,
                        what: format!("invalid multi-frame header OBU: {err}"),
                    })?;
                    let PayloadStatus::Parsed(ParsedObu::MultiFrameHeader(mfh)) = parsed else {
                        return Err(mux_err(xlayer_u8, "failed to parse multi-frame header OBU"));
                    };
                    let mfh_seq_header_id = SequenceHeaderId::try_new(mfh.mfh_seq_header_id)
                        .ok_or_else(|| mux_err(xlayer_u8, "MFH seq_header_id out of range"))?;
                    let raw_id = u32::try_from(mfh.mfh_id())
                        .map_err(|_| mux_err(xlayer_u8, "MFH id overflows u32"))?;
                    let mfh_id = MfhId::from_raw(raw_id);
                    if !mfh_id.in_range() {
                        return Err(mux_err(xlayer_u8, "MFH id out of range"));
                    }
                    mfhs[mfh_id.get() as usize] = Some(MultiFrameHeaderRecord {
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
                    });
                }
                obu_type if is_frame_bearing(obu_type) => {
                    let is_first = if obu_type.is_tile_group() {
                        read_is_first_tile_group(obu, xlayer_u8)?
                    } else {
                        true
                    };
                    if is_first {
                        inspect_frame_obu(
                            obu,
                            xlayer_u8,
                            first_picture_in_tu,
                            &sequences,
                            &mfhs,
                            &mut active_seq_id,
                            &mut ref_order,
                            &mut observed_max_tiles,
                            &mut observed_max_tile_cols,
                            &mut tu_frame_dims,
                            &mut tu_doh,
                        )?;
                        tu_mlayer = tu_mlayer.max(usize::from(obu.header.embedded_layer_id.get()));
                        first_picture_in_tu = false;
                    }
                }
                _ => {}
            }
        }

        if tu_idx == 0 && !has_seq {
            return Err(mux_err(
                xlayer_u8,
                "first temporal unit must contain OBU_SEQUENCE_HEADER",
            ));
        }
        if tu_doh.output_hints.is_empty() {
            return Err(Error::MuxInputInvalid {
                xlayer: xlayer_u8,
                what: format!("temporal unit {tu_idx} has no coded output frame unit (§ 7.3.6)"),
            });
        }
        let active = active_seq_id
            .and_then(|id| sequences[id].as_ref())
            .ok_or_else(|| mux_err(xlayer_u8, "no active sequence header"))?;
        let presence = active.general.mlayer_dependency_map.presence_map();
        let declared = core::array::from_fn(|l| active_ci[l].is_some());
        let sources = presence.content_interpretation_sources(declared);
        let mut cur = tu_mlayer;
        let tu_timing = loop {
            if let Some(timing) = active_ci[cur] {
                break timing;
            }
            let Some(next) = sources[cur].map(|id| usize::from(id.get())) else {
                break None;
            };
            if next == cur {
                break None;
            }
            cur = next;
        };
        if let Some(rate) = sequence_display_rate(active, tu_timing) {
            max_display_rate = Some(max_display_rate.map_or(rate, |prev| prev.max(rate)));
        } else {
            display_rate_unresolved = true;
        }
        per_tu_has_rap.push(has_rap || has_seq);
        per_tu_dims.push(tu_frame_dims.unwrap_or((
            active.general.max_frame_width.get(),
            active.general.max_frame_height.get(),
        )));
        per_tu_doh.push(tu_doh);
        per_tu_timing.push(tu_timing);
    }

    Ok(ParsedSubStream {
        xlayer,
        obus,
        tu_ranges,
        all_sequences,
        per_tu_has_rap,
        per_tu_dims,
        per_tu_doh,
        used_local_lcr_ids: local_lcr_ids,
        needs_direct_global_lcr,
        per_tu_timing,
        max_display_rate: if display_rate_unresolved {
            None
        } else {
            max_display_rate
        },
        max_profile,
        max_level,
        max_tier,
        max_mlayer_id,
        max_tlayer_id,
        max_mlayer_count,
        observed_max_tiles,
        observed_max_tile_cols,
        monotonic_output_order: monotonic.unwrap_or(true),
        atlas_format,
    })
}

const fn is_atlas_compatible_color(color: DerivedColorInfo) -> bool {
    let bt709 = ColorPrimariesTriple {
        color_primaries: 1,
        transfer_characteristics: 1,
        matrix_coefficients: 1,
    };
    !color.full_range
        && ((color.code_points.color_primaries == 2
            && color.code_points.transfer_characteristics == 2
            && color.code_points.matrix_coefficients == 2)
            || (color.code_points.color_primaries == bt709.color_primaries
                && color.code_points.transfer_characteristics == bt709.transfer_characteristics
                && color.code_points.matrix_coefficients == bt709.matrix_coefficients))
}

#[cold]
#[inline(never)]
#[expect(
    clippy::too_many_arguments,
    reason = "single-pass frame header inspection updates stream state without extra wrappers"
)]
fn inspect_frame_obu(
    obu: &ObuEnvelope<'_>,
    xlayer_u8: u8,
    first_picture_in_tu: bool,
    sequences: &[Option<SequenceHeader>; SEQ_SLOTS],
    mfhs: &[Option<MultiFrameHeaderRecord>; MFH_SLOTS],
    active_seq_id: &mut Option<usize>,
    ref_order: &mut ReferenceHeaderState,
    observed_max_tiles: &mut u32,
    observed_max_tile_cols: &mut u32,
    tu_frame_dims: &mut Option<(u32, u32)>,
    tu_doh: &mut TuDoh,
) -> Result<()> {
    let obu_type = obu.header.obu_type;
    let mut prefix_reader = BitReader::new(obu.payload, obu.payload_offset());
    let prefix = if obu_type.is_tile_group() {
        parse_tile_group_prefix(&mut prefix_reader, obu_type, Some(first_picture_in_tu))
            .map_err(|err| Error::MuxInputInvalid {
                xlayer: xlayer_u8,
                what: format!("invalid tile-group prefix: {err}"),
            })?
            .frame_header
            .ok_or_else(|| mux_err(xlayer_u8, "first tile group missing frame header prefix"))?
    } else {
        parse_frame_header_prefix(&mut prefix_reader, obu_type, Some(first_picture_in_tu)).map_err(
            |err| Error::MuxInputInvalid {
                xlayer: xlayer_u8,
                what: format!("invalid frame header prefix: {err}"),
            },
        )?
    };
    let mfh_record = if prefix.cur_mfh_id.is_zero() {
        None
    } else {
        let idx = prefix.cur_mfh_id.get() as usize;
        Some(
            mfhs.get(idx)
                .and_then(Option::as_ref)
                .ok_or_else(|| mux_err(xlayer_u8, "frame references unavailable MFH"))?,
        )
    };
    let seq_id = if prefix.cur_mfh_id.is_zero() {
        prefix
            .referenced_sequence_header_id
            .map(|id| usize::from(id.get()))
            .or(*active_seq_id)
    } else {
        mfh_record.map(|rec| usize::from(rec.mfh_seq_header_id.get()))
    }
    .ok_or_else(|| mux_err(xlayer_u8, "frame header has no active sequence header"))?;
    let seq = sequences
        .get(seq_id)
        .and_then(Option::as_ref)
        .ok_or_else(|| mux_err(xlayer_u8, "frame references unavailable sequence header"))?;
    *active_seq_id = Some(seq_id);

    let mut reader = BitReader::new(obu.payload, obu.payload_offset());
    if obu_type.is_tile_group() {
        let _ = reader.read_bit().map_err(|err| Error::MuxInputInvalid {
            xlayer: xlayer_u8,
            what: format!("truncated tile group OBU: {err}"),
        })?;
    }
    let num_refs = seq.inter.as_ref().map_or(8usize, |inter| {
        usize::from(inter.num_ref_frames).min(REF_SLOTS)
    });
    if obu_type == ObuType::ClosedLoopKey && first_picture_in_tu {
        ref_order.clk_reset(num_refs);
    } else {
        ref_order.num_ref_frames = num_refs as u8;
    }
    ref_order.prepare_for_frame(obu_type, first_picture_in_tu);
    let input = FrameHeaderParseInput {
        obu_type,
        obu_mlayer_id: obu.header.embedded_layer_id,
        obu_tlayer_id: obu.header.temporal_layer_id,
        first_picture_in_tu,
        active_sequence: Some(seq),
        mfh_record,
        reference_state: Some(ref_order),
    };
    let core =
        parse_frame_header_core(&mut reader, &input).map_err(|err| Error::MuxInputInvalid {
            xlayer: xlayer_u8,
            what: format!("invalid frame header: {err}"),
        })?;
    if core.status.is_truncated_in_modeled_region() {
        return Err(mux_err(xlayer_u8, "truncated frame header"));
    }
    if core.status == FrameHeaderParseStatus::ShowExistingFrameComplete
        && !matches!(core.sef_trailing_bits, Some(SefTrailingBits::Valid))
    {
        return Err(mux_err(
            xlayer_u8,
            "invalid show-existing-frame trailing bits",
        ));
    }

    if let Some(tile_info) = core.tile_info.as_ref() {
        *observed_max_tile_cols = (*observed_max_tile_cols).max(tile_info.tile_cols);
        *observed_max_tiles =
            (*observed_max_tiles).max(tile_info.tile_cols.saturating_mul(tile_info.tile_rows));
    }
    let frame_w = core
        .frame_size
        .map_or(seq.general.max_frame_width.get(), |s| s.width);
    let frame_h = core
        .frame_size
        .map_or(seq.general.max_frame_height.get(), |s| s.height);
    if core.frame_size.is_some() {
        *tu_frame_dims = Some((frame_w, frame_h));
    }

    let oh_bits = seq.inter.as_ref().map_or(0, |inter| inter.order_hint_bits);
    tu_doh.order_hint_bits.get_or_insert(oh_bits);

    if matches!(obu_type, ObuType::LeadingSef | ObuType::RegularSef) {
        let valid_facts = core
            .frame_to_show_map_idx
            .and_then(|idx| usize::try_from(idx).ok())
            .filter(|&idx| idx < num_refs)
            .and_then(|idx| ref_order.valid_facts(idx));
        if let Some(facts) = valid_facts {
            *tu_frame_dims = Some((facts.width, facts.height));
        }
        let hint = if oh_bits == 0 {
            Some(0)
        } else {
            valid_facts.and(core.order_hint)
        };
        tu_doh.output_hints.push((oh_bits, hint));
        return Ok(());
    }

    if core.frame_type == Some(FrameType::Switch) && core.restricted_prediction_switch == Some(true)
    {
        ref_order.restrict_for_switch(
            obu.header.embedded_layer_id,
            seq.general.mlayer_dependency_map.presence_map(),
        );
    }
    let resolved_full_hint = if oh_bits == 0 {
        Some(0)
    } else {
        core.order_hint
    };
    let immediate = core.immediate_output_frame.unwrap_or(false);
    let implicit = core.implicit_output_frame.unwrap_or(false);
    if let (Some(lsb), Some(full), Some(refresh), Some((base_q_idx, delta_q_u_ac, delta_q_v_ac))) = (
        core.order_hint_lsb,
        resolved_full_hint,
        core.refresh_frame_flags,
        ReferenceHeaderState::effective_quantizer(Some(ref_order), &core),
    ) {
        let frame_type = core.frame_type.unwrap_or(FrameType::Key);
        let is_key_or_switch = matches!(frame_type, FrameType::Key | FrameType::Switch);
        let (num_total_refs, saved_hints, saved_gm) = core.saved_global_motion_state();
        let facts = RefSlotFacts {
            order_hint: full,
            order_hint_lsb: lsb,
            width: frame_w,
            height: frame_h,
            base_q_idx,
            delta_q_u_ac,
            delta_q_v_ac,
            implicit_output_frame: implicit,
            immediate_output_frame: immediate,
            frame_type,
            long_term_id: core.long_term_id.and_then(|id| u32::try_from(id).ok()),
            lr_frame_filter_class_counts: RefSlotFacts::lr_class_counts(core.lr_params.as_ref()),
            mlayer_id: obu.header.embedded_layer_id.get(),
            tlayer_id: obu.header.temporal_layer_id.get(),
            num_total_refs,
        };
        ref_order.apply_refresh(refresh, is_key_or_switch, facts);
        ref_order.set_saved_gm(refresh, is_key_or_switch, saved_hints, saved_gm);
        ref_order.note_open_loop_frame(
            obu.header.embedded_layer_id,
            obu_type,
            first_picture_in_tu,
            refresh,
        );
    } else {
        ref_order.poison_all();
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
        tu_doh.output_hints.push((oh_bits, resolved_full_hint));
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn verify_doh_alignment(streams: &[ParsedSubStream<'_>], tu_count: usize) -> Result<()> {
    for tu_idx in 0..tu_count {
        let mut expected_bits: Option<u8> = None;
        let mut expected_hint: Option<u32> = None;
        for sub in streams {
            let doh = &sub.per_tu_doh[tu_idx];
            let bits = doh.order_hint_bits.ok_or_else(|| Error::MuxInputInvalid {
                xlayer: sub.xlayer.get(),
                what: format!(
                    "DOH constraint check failed in temporal unit {tu_idx}: unresolved OrderHintBits"
                ),
            })?;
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
            for &(frame_bits, hint) in &doh.output_hints {
                if frame_bits != bits {
                    return Err(Error::MuxInputInvalid {
                        xlayer: sub.xlayer.get(),
                        what: format!(
                            "DOH constraint mismatch in temporal unit {tu_idx}: OrderHintBits {frame_bits} != {bits}"
                        ),
                    });
                }
                let hint = hint.ok_or_else(|| Error::MuxInputInvalid {
                    xlayer: sub.xlayer.get(),
                    what: format!(
                        "DOH constraint check failed in temporal unit {tu_idx}: unresolved full OrderHint"
                    ),
                })?;
                if let Some(first_hint) = expected_hint {
                    if first_hint != hint {
                        return Err(Error::MuxInputInvalid {
                            xlayer: sub.xlayer.get(),
                            what: format!(
                                "DOH constraint mismatch in temporal unit {tu_idx}: full OrderHint {hint} != {first_hint}"
                            ),
                        });
                    }
                } else {
                    expected_hint = Some(hint);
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
        let mut sub_has_422 = false;
        let mut sub_has_444 = false;
        for seq in &sub.all_sequences {
            match seq.general.seq_profile_idc.get() {
                3 => {
                    sub_has_422 = true;
                    has_422_profile = true;
                }
                4 => {
                    sub_has_444 = true;
                    has_444_profile = true;
                }
                _ => {}
            }
        }
        let sub_profile = if sub_has_422 && sub_has_444 {
            ProfileIdc::Configurable
        } else {
            sub.max_profile
        };
        if sub.max_mlayer_id.get() > 0 {
            has_embedded = true;
        }
        max_profile_raw = max_profile_raw.max(sub_profile.get());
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
            max_profile: sub_profile,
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
fn verify_output_times(parsed: &[ParsedSubStream<'_>], tu_count: usize) -> Result<()> {
    if tu_count <= 1 {
        return Ok(());
    }
    for tu_idx in 0..tu_count {
        let mut expected_interval: Option<(u128, u128)> = None;
        let mut saw_none = false;
        for sub in parsed {
            match sub.per_tu_timing[tu_idx] {
                None => {
                    if expected_interval.is_some() {
                        return Err(mux_err(
                            sub.xlayer.get(),
                            "sub-stream omits timing_info while another signals picture intervals (§ 7.3.1)",
                        ));
                    }
                    saw_none = true;
                }
                Some(ti) => {
                    let Some(ticks_minus_1) = ti.num_ticks_per_picture_minus_1 else {
                        return Err(mux_err(
                            sub.xlayer.get(),
                            "variable-interval timing_info cannot verify shared temporal-unit output times (§ 7.3.1)",
                        ));
                    };
                    if saw_none {
                        return Err(mux_err(
                            sub.xlayer.get(),
                            "sub-stream signals timing_info while another omits it (§ 7.3.1)",
                        ));
                    }
                    let num =
                        u128::from(ti.num_units_in_display_tick) * (u128::from(ticks_minus_1) + 1);
                    let den = u128::from(ti.time_scale);
                    if let Some((exp_num, exp_den)) = expected_interval {
                        if num * exp_den != exp_num * den {
                            return Err(mux_err(
                                sub.xlayer.get(),
                                "sub-stream timing_info picture interval disagrees with another sub-stream (§ 7.3.1)",
                            ));
                        }
                    } else {
                        expected_interval = Some((num, den));
                    }
                }
            }
        }
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn sequence_display_rate(seq: &SequenceHeader, timing: Option<TimingInfo>) -> Option<u64> {
    if let Some(ti) = timing
        && ti.num_units_in_display_tick > 0
        && ti.time_scale > 0
        && let Some(ticks_minus_1) = ti.num_ticks_per_picture_minus_1
    {
        let area = u128::from(seq.general.max_frame_width.get())
            * u128::from(seq.general.max_frame_height.get());
        let layers = u128::from(seq.general.seq_max_mlayer_count.get().max(1));
        let ticks_per_picture = u128::from(ticks_minus_1) + 1;
        let rate = (area * layers * u128::from(ti.time_scale))
            .div_ceil(u128::from(ti.num_units_in_display_tick) * ticks_per_picture);
        return Some(u64::try_from(rate).unwrap_or(u64::MAX));
    }
    level_rate_limits(seq.general.seq_level_idx.get()).map(|r| r.max_display_rate)
}

#[cold]
#[inline(never)]
fn msdo_level_fits(desc: &MultistreamDescriptor, streams: &[ParsedSubStream<'_>]) -> bool {
    let Ok(msdo) = build_msdo(desc) else {
        return false;
    };
    let Some(agg_rates) = level_rate_limits(desc.level_idx.get()) else {
        return false;
    };
    let per_stream_rate_cap = agg_rates.max_display_rate / 4;
    let mut total_display_rate = 0u64;
    for sub in streams {
        let Some(sub_rate) = sub.max_display_rate else {
            return false;
        };
        if sub_rate > per_stream_rate_cap {
            return false;
        }
        total_display_rate = total_display_rate.saturating_add(sub_rate);
        if total_display_rate > agg_rates.max_display_rate {
            return false;
        }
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
    xlayer: ExtendedLayerId,
    obus: &[ObuEnvelope<'_>],
    seen_local_lcr_ids: &mut u8,
    global_lcr_id: u8,
    options: MuxOptions,
) -> Result<()> {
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
                    return Err(mux_err(xlayer.get(), "failed to parse sequence header"));
                };
                let lcr_id = seq.general.seq_lcr_id.get();
                if lcr_id == 0 || (*seen_local_lcr_ids & (1u8 << lcr_id)) == 0 {
                    seq.general.seq_lcr_id = LcrId::from_bits(global_lcr_id);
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
                    return Err(mux_err(xlayer.get(), "failed to parse local LCR"));
                };
                if let LayerConfigurationRecord::Local(local) = &mut *record {
                    *seen_local_lcr_ids |= 1u8 << local.local_id;
                    local.xlayer_id = xlayer.get();
                    local.global_id = if options.layer_records >= 1 {
                        global_lcr_id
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
                let len = u32::try_from(full_bytes.len())
                    .map_err(|_| mux_err(xlayer.get(), "rewritten local LCR exceeds u32::MAX"))?;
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
fn read_is_first_tile_group(obu: &ObuEnvelope<'_>, xlayer: u8) -> Result<bool> {
    let mut reader = BitReader::new(obu.payload, obu.payload_offset());
    let bit = reader.read_bit().map_err(|err| Error::MuxInputInvalid {
        xlayer,
        what: format!("truncated tile-group OBU: {err}"),
    })?;
    Ok(bit != 0)
}

#[cfg(test)]
#[path = "mux_tests.rs"]
mod tests;
