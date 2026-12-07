// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `splot inspect` — print OBUs and headers from a bitstream.

use std::io::{self, BufWriter, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context as _, Result};
use clap::Args;
use serde::{Serialize, Serializer};
use splot_core::annexb::ObuEnvelope;
use splot_core::bitio::BitReader;
use splot_core::headers::buffer_removal_timing::parse_buffer_removal_timing;
use splot_core::headers::content_interpretation::parse_content_interpretation;
use splot_core::headers::film_grain::parse_film_grain;
use splot_core::headers::frame::{
    CdefParams, DeltaQParams, FilmGrainConfig, FrameHeaderCore, FrameHeaderParseInput,
    FrameHeaderParseStatus, FrameHeaderPrefix, FrameSize, FrameType, GdfParams, InterStop,
    InterpolationFilter, MvPrecision, QmSetLevels, QuantizationParams, SefTrailingBits,
    TipFrameMode, WienerNsFrameFilterBank, parse_frame_header_core,
};
use splot_core::headers::metadata::{parse_metadata_group, parse_metadata_short};
use splot_core::headers::operating_point_set::parse_operating_point_set;
use splot_core::headers::quantizer_matrix::parse_quantizer_matrix;
use splot_core::headers::sequence::{
    MAX_SEQ_NUM, SequenceHeader, SequenceHeaderId, parse_sequence_header,
};
use splot_core::headers::tile_group::{
    TileFramingDefect, TileGroupLayout, parse_tile_group_framing, parse_tile_group_structure,
};
use splot_core::hls::{MAX_MFH_NUM, MfhId, MultiFrameHeaderRecord, parse_multi_frame_header};
use splot_core::ivf::{IvfFrame, IvfHeader};
use splot_core::obu::{FramePayloadPrefix, ObuHeader, ParsedObu, PayloadStatus};
use splot_core::stream::{ParsedBitstream, parse_bitstream_partial};
use splot_core::types::ObuType;

use crate::commands::atlas::AtlasSegmentView;
use crate::commands::read_input;

/// Arguments for `splot inspect`.
#[derive(Args, Debug)]
pub(crate) struct InspectArgs {
    /// Path to a raw AV2 Annex B bitstream or IVF-wrapped Annex B stream.
    input: PathBuf,
    /// Emit the inspection as JSON.
    #[arg(long)]
    json: bool,
    /// Print only OBU headers (omit payload sizes in text output).
    #[arg(long)]
    headers: bool,
}

macro_rules! jval_enum {
    ($($var:ident($ty:ty)),* $(,)?) => {
        enum JVal { Leaf(serde_json::Value), Arr(Vec<Self>), $($var($ty)),* }
        impl Serialize for JVal {
            fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
                match self {
                    Self::Leaf(v) => v.serialize(s),
                    Self::Arr(v) => v.serialize(s),
                    $(Self::$var(v) => v.serialize(s)),*
                }
            }
        }
        $(impl From<$ty> for JVal { fn from(v: $ty) -> Self { Self::$var(v) } })*
    };
}

jval_enum!(
    Obj(JsonObj),
    Header(ObuHeader),
    Atlas(Box<AtlasSegmentView>),
    FrameSize(FrameSize),
    Quant(QuantizationParams),
    DeltaQ(DeltaQParams),
    Gdf(GdfParams),
    Cdef(CdefParams),
    FilmGrain(FilmGrainConfig),
    Wiener(Box<WienerNsFrameFilterBank>),
    QmLevels(Vec<QmSetLevels>),
);

impl From<Vec<JsonObj>> for JVal {
    fn from(v: Vec<JsonObj>) -> Self {
        Self::Arr(v.into_iter().map(Self::Obj).collect())
    }
}

struct JsonObj(Vec<(&'static str, JVal)>);

impl Serialize for JsonObj {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap as _;
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (k, v) in &self.0 {
            map.serialize_entry(k, v)?;
        }
        map.end()
    }
}

impl JsonObj {
    fn new() -> Self {
        Self(Vec::new())
    }
    fn set(&mut self, k: &'static str, v: impl Serialize) {
        if let Ok(val) = serde_json::to_value(v) {
            self.0.push((k, JVal::Leaf(val)));
        }
    }
    fn val(&mut self, k: &'static str, v: impl Into<JVal>) {
        self.0.push((k, v.into()));
    }
    fn opt<T: Serialize>(&mut self, k: &'static str, v: Option<T>) {
        if let Some(v) = v {
            self.set(k, v);
        }
    }
    fn opt_val<T: Into<JVal>>(&mut self, k: &'static str, v: Option<T>) {
        if let Some(v) = v {
            self.val(k, v);
        }
    }
    fn vec<T: Serialize>(&mut self, k: &'static str, v: &[T]) {
        if !v.is_empty() {
            self.set(k, v);
        }
    }
    fn vec_obj(&mut self, k: &'static str, v: Vec<Self>) {
        if !v.is_empty() {
            self.val(k, v);
        }
    }
}

macro_rules! jobj_push {
    ($o:ident;) => {};
    ($o:ident; $k:literal: $v:expr $(, $($rest:tt)*)?) => { $o.set($k, $v); jobj_push!($o; $($($rest)*)?); };
    ($o:ident; ? $k:literal: $v:expr $(, $($rest:tt)*)?) => { $o.opt($k, $v); jobj_push!($o; $($($rest)*)?); };
    ($o:ident; @ $k:literal: $v:expr $(, $($rest:tt)*)?) => { $o.val($k, $v); jobj_push!($o; $($($rest)*)?); };
    ($o:ident; ?@ $k:literal: $v:expr $(, $($rest:tt)*)?) => { $o.opt_val($k, $v); jobj_push!($o; $($($rest)*)?); };
    ($o:ident; [] $k:literal: $v:expr $(, $($rest:tt)*)?) => { $o.vec($k, $v); jobj_push!($o; $($($rest)*)?); };
    ($o:ident; [@] $k:literal: $v:expr $(, $($rest:tt)*)?) => { $o.vec_obj($k, $v); jobj_push!($o; $($($rest)*)?); };
}

macro_rules! jobj {
    ($($tt:tt)*) => {{ let mut o = JsonObj::new(); jobj_push!(o; $($tt)*); o }};
}

fn inspect_record(
    index: usize,
    obu: &ObuEnvelope<'_>,
    sequences: &mut [Option<Box<SequenceHeader>>; MAX_SEQ_NUM as usize],
    multi_frame_headers: &mut [Option<Box<MultiFrameHeaderRecord>>; MAX_MFH_NUM as usize],
    ivf_header: Option<IvfHeader>,
    ivf_frame: Option<IvfFrame<'_>>,
) -> JsonObj {
    let payload = obu.payload_status();
    let payload_status = inspect_payload_status(&payload);
    let (prefix, parsed) = match payload {
        Ok(PayloadStatus::Parsed(parsed)) => (None, Some(parsed)),
        Ok(PayloadStatus::PrefixParsed { prefix, .. }) => (Some(prefix), None),
        Err(_) | Ok(PayloadStatus::Unimplemented { .. }) => (None, partial_payload(obu)),
        _ => (None, None),
    };
    let frame_prefix = match prefix {
        Some(FramePayloadPrefix::FrameHeader(p)) => Some(p),
        Some(FramePayloadPrefix::TileGroup(g)) => g.frame_header,
        _ => None,
    };
    let (core_view, tile_view) =
        inspect_frame_views(obu, frame_prefix.as_ref(), sequences, multi_frame_headers);
    let syntax = parsed.and_then(|p| inspect_syntax(p, obu, sequences, multi_frame_headers));
    let mut obj = jobj! {
        "index": index, "byte_offset": obu.offset.get(), "size": obu.size, "payload_len": obu.payload.len(),
        ?@"ivf_header": ivf_header.map(|h| jobj! {
            "fourcc": fourcc_string(h.fourcc), "width": h.width, "height": h.height,
            "timebase_denominator": h.timebase_denominator, "timebase_numerator": h.timebase_numerator,
            "declared_frame_count": h.frame_count
        }),
        ?@"ivf_frame": ivf_frame.map(|f| jobj! {
            "index": f.index, "header_offset": f.header_offset.get(),
            "payload_offset": f.payload_offset.get(), "size": f.size, "pts": f.pts
        }),
        @"payload_status": payload_status
    };
    if let Some((k, v)) = syntax {
        obj.val(k, v);
    }
    jobj_push!(obj;
        ?@"frame_header_prefix": frame_prefix.as_ref().map(|p| jobj! {
            "payload_kind": "frame_header_prefix", "prefix_status": "activation_fields_only",
            "cur_mfh_id": p.cur_mfh_id.get(),
            ?"seq_header_id_in_frame_header": p.seq_header_id_in_frame_header,
            ?"referenced_sequence_header_id": p.referenced_sequence_header_id.map(SequenceHeaderId::get),
            "is_key_frame": p.is_key_frame, "is_bridge": p.is_bridge, "is_regular": p.is_regular
        }),
        ?@"frame_header_core": core_view,
        ?@"frame_header_copy": frame_header_copy_view(obu, prefix),
        ?@"tile_group_structure": tile_view,
        @"header": obu.header
    );
    obj
}

fn inspect_syntax(
    parsed: ParsedObu,
    obu: &ObuEnvelope<'_>,
    sequences: &mut [Option<Box<SequenceHeader>>; MAX_SEQ_NUM as usize],
    multi_frame_headers: &mut [Option<Box<MultiFrameHeaderRecord>>; MAX_MFH_NUM as usize],
) -> Option<(&'static str, JVal)> {
    let pair = |k, v: JsonObj| Some((k, JVal::Obj(v)));
    match parsed {
        ParsedObu::SequenceHeader(seq) => {
            let g = &seq.general;
            let view = jobj! {
                "seq_header_id": g.seq_header_id.get(), "seq_profile_idc": g.seq_profile_idc.get(),
                "single_picture_header_flag": g.single_picture_header_flag,
                "chroma_format_idc": g.chroma_format_idc.get(), "bit_depth": g.bit_depth_idc.bit_depth(),
                "max_tlayer_id": g.max_tlayer_id.get(), "max_mlayer_id": g.max_mlayer_id.get(),
                "fully_parsed": seq.is_fully_parsed(), ?"unimplemented_at": seq.unimplemented_at,
                @"children": jobj! {
                    "partition": seq.partition.is_some(), "segment": seq.segment.is_some(),
                    "intra": seq.intra.is_some(), "inter": seq.inter.is_some(),
                    "screen_content": seq.screen_content.is_some(),
                    "transform_quant_entropy": seq.transform_quant_entropy.is_some(),
                    "filter": seq.filter.is_some(), "tile": seq.tile.is_some(),
                    "film_grain_params_present": seq.film_grain_params_present.is_some()
                }
            };
            if let Some(slot) = sequences.get_mut(usize::from(g.seq_header_id.get())) {
                *slot = Some(seq);
            }
            pair("sequence_header", view)
        }
        ParsedObu::MultiFrameHeader(mfh) => {
            if mfh.mfh_id_in_range()
                && mfh.seq_header_id_in_range()
                && let Some(seq_id) = SequenceHeaderId::try_new(mfh.mfh_seq_header_id)
                && let Ok(id) = u32::try_from(mfh.mfh_id())
                && let Some(slot) = multi_frame_headers.get_mut(id as usize)
            {
                *slot = Some(Box::new(MultiFrameHeaderRecord {
                    mfh_id: MfhId::from_raw(id),
                    mfh_seq_header_id: seq_id,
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
                }));
            }
            None
        }
        ParsedObu::AtlasSegment(atlas) => Some((
            "atlas_segment",
            JVal::Atlas(Box::new(AtlasSegmentView::new(*atlas))),
        )),
        ParsedObu::BufferRemovalTiming(brt) => {
            let ops_ref = brt.ops_reference();
            pair(
                "buffer_removal_timing",
                jobj! {
                    "ops_dependent": brt.is_ops_dependent(),
                    ?"br_ops_id": ops_ref.map(|(id, _)| id), ?"br_ops_cnt": ops_ref.map(|(_, cnt)| cnt),
                    ?"op_count": ops_ref.map(|_| brt.op_timings().len()),
                    ?"br_time": brt.extended_layer_time()
                },
            )
        }
        ParsedObu::OperatingPointSet(ops) => pair(
            "operating_point_set",
            jobj! {
                "xlayer_id": ops.xlayer_id.get(), "is_global": ops.is_global(),
                "reset_flag": ops.reset_flag, "ops_id": ops.ops_id, "ops_cnt": ops.ops_cnt,
                "payload_count": ops.payloads.len(),
                ?"mlayer_info_idc": ops.mlayer_info_idc, ?"local_reserved_2bits": ops.local_reserved_2bits
            },
        ),
        ParsedObu::QuantizationMatrix(qm) => {
            let levels: Vec<_> = qm
                .levels
                .iter()
                .map(|l| {
                    let shapes: Vec<&str> = l
                        .matrices
                        .as_ref()
                        .map(|ms| ms.iter().map(|t| t.transform.shape_label()).collect())
                        .unwrap_or_default();
                    jobj! { "level": l.level, "is_default": l.is_default, "matrix_shapes": shapes }
                })
                .collect();
            pair(
                "quantizer_matrix",
                jobj! {
                    "qm_bit_map": qm.qm_bit_map, "num_planes": qm.num_planes,
                    "is_reset": qm.is_reset(), @"levels": levels
                },
            )
        }
        ParsedObu::FilmGrain(fg) => {
            let models: Vec<_> = fg.models.iter().map(|u| jobj! {
                "slot": u.slot, "chroma_scaling_from_luma": u.model.chroma_scaling_from_luma,
                "num_y_points": u.model.num_y_points, "num_cb_points": u.model.num_cb_points,
                "num_cr_points": u.model.num_cr_points, "ar_coeff_lag": u.model.ar_coeff_lag,
                "overlap_flag": u.model.overlap_flag,
                "clip_to_restricted_range": u.model.clip_to_restricted_range,
                "film_grain_block_size": u.model.film_grain_block_size
            }).collect();
            let slots: Vec<u8> = fg.models.iter().map(|u| u.slot).collect();
            pair(
                "film_grain",
                jobj! {
                    "fgm_update_flags": fg.update_flags, "fgm_chroma_idc": fg.chroma_idc,
                    "monochrome": fg.monochrome, "updated_slots": slots, @"models": models
                },
            )
        }
        ParsedObu::ContentInterpretation(ci) => pair(
            "content_interpretation",
            jobj! {
                "scan_type_idc": ci.scan_type_idc.get(),
                "color_description_present": ci.color_description.is_some(),
                "chroma_sample_position_present": ci.chroma_sample_position.is_some(),
                "aspect_ratio_info_present": ci.aspect_ratio.is_some(),
                "timing_info_present": ci.timing_info.is_some(),
                "reserved_2bit": ci.reserved_2bit
            },
        ),
        ParsedObu::Padding(p) => pair(
            "padding",
            jobj! {
                "padding_len": p.padding_len, "trailing_len": p.trailing_len
            },
        ),
        ParsedObu::MetadataShort(m) => pair(
            "metadata_short",
            jobj! {
                "is_suffix": m.metadata_is_suffix, "layer_idc": m.muh_layer_idc,
                "cancel": m.muh_cancel_flag, "persistence_idc": m.muh_persistence_idc,
                "metadata_type": m.metadata_type.value(), "metadata_type_name": m.metadata_type.spec_name(),
                ?@"unit": m.unit.as_ref().map(|u| jobj! {
                    "metadata_type": u.metadata_type.value(),
                    "metadata_type_name": u.metadata_type.spec_name(), "payload_size": u.payload_size
                })
            },
        ),
        ParsedObu::MetadataGroup(g) => {
            let units: Vec<_> = g.units.iter().map(|u| jobj! {
                "metadata_type": u.metadata_type.value(),
                "metadata_type_name": u.metadata_type.spec_name(),
                "cancel": u.muh_cancel_flag, ?"payload_size": u.muh_payload_size, ?"layer_idc": u.muh_layer_idc
            }).collect();
            pair(
                "metadata_group",
                jobj! {
                    "is_suffix": g.metadata_is_suffix, "necessity_idc": g.metadata_necessity_idc,
                    "application_id": g.metadata_application_id, "unit_count": g.units.len(), @"units": units
                },
            )
        }
        _ => None,
    }
}

fn partial_payload(obu: &ObuEnvelope<'_>) -> Option<ParsedObu> {
    let mut reader = BitReader::new(obu.payload, obu.payload_offset());
    let layer = obu.header.extended_layer_id;
    Some(match obu.header.obu_type {
        ObuType::SequenceHeader => {
            ParsedObu::SequenceHeader(Box::new(parse_sequence_header(&mut reader).ok()?))
        }
        ObuType::MultiFrameHeader => {
            ParsedObu::MultiFrameHeader(Box::new(parse_multi_frame_header(&mut reader).ok()?))
        }
        ObuType::OperatingPointSet => ParsedObu::OperatingPointSet(Box::new(
            parse_operating_point_set(&mut reader, layer).ok()?,
        )),
        ObuType::BufferRemovalTiming => {
            ParsedObu::BufferRemovalTiming(parse_buffer_removal_timing(&mut reader).ok()?)
        }
        ObuType::QuantizationMatrix => {
            ParsedObu::QuantizationMatrix(Box::new(parse_quantizer_matrix(&mut reader).ok()?))
        }
        ObuType::FilmGrain => ParsedObu::FilmGrain(Box::new(parse_film_grain(&mut reader).ok()?)),
        ObuType::ContentInterpretation => {
            ParsedObu::ContentInterpretation(parse_content_interpretation(&mut reader).ok()?)
        }
        ObuType::MetadataShort => ParsedObu::MetadataShort(Box::new(
            parse_metadata_short(&mut reader, obu.payload.len()).ok()?,
        )),
        ObuType::MetadataGroup => {
            ParsedObu::MetadataGroup(Box::new(parse_metadata_group(&mut reader, layer).ok()?))
        }
        _ => return None,
    })
}

fn fourcc_string(fourcc: [u8; 4]) -> String {
    fourcc
        .iter()
        .map(|&b| {
            if b.is_ascii_graphic() || b == b' ' {
                char::from(b)
            } else {
                '.'
            }
        })
        .collect()
}

fn inspect_frame_views(
    obu: &ObuEnvelope<'_>,
    prefix: Option<&FrameHeaderPrefix>,
    sequences: &[Option<Box<SequenceHeader>>; MAX_SEQ_NUM as usize],
    multi_frame_headers: &[Option<Box<MultiFrameHeaderRecord>>; MAX_MFH_NUM as usize],
) -> (Option<JsonObj>, Option<JsonObj>) {
    let Some(prefix) = prefix else {
        return (None, None);
    };
    let mfh_record = (!prefix.cur_mfh_id.is_zero() && prefix.cur_mfh_id.in_range())
        .then(|| {
            multi_frame_headers
                .get(prefix.cur_mfh_id.get() as usize)
                .and_then(Option::as_deref)
        })
        .flatten();
    let active_sequence = if prefix.cur_mfh_id.is_zero() {
        prefix.referenced_sequence_header_id
    } else {
        mfh_record.map(|r| r.mfh_seq_header_id)
    }
    .and_then(|id| {
        sequences
            .get(usize::from(id.get()))
            .and_then(Option::as_deref)
    });
    let obu_type = obu.header.obu_type;
    let mut reader = BitReader::new(obu.payload, obu.payload_offset());
    let is_tile_group = obu_type.is_tile_group();
    if is_tile_group && reader.read_bit().is_err() {
        return (None, None);
    }
    let input = FrameHeaderParseInput {
        obu_type,
        obu_mlayer_id: obu.header.embedded_layer_id,
        obu_tlayer_id: obu.header.temporal_layer_id,
        first_picture_in_tu: false,
        active_sequence,
        mfh_record,
        reference_state: None,
    };
    let Ok(core) = parse_frame_header_core(&mut reader, &input) else {
        return (None, None);
    };
    let tile_view = (is_tile_group
        && core.status == FrameHeaderParseStatus::IntraHeaderComplete
        && core.frame_is_intra == Some(true))
    .then(|| {
        let tile_info = core.tile_info.as_ref()?;
        let layout = TileGroupLayout::from(tile_info);
        let s = parse_tile_group_structure(&mut reader, layout, obu.payload.len() as u64).ok()?;
        let (mut tile_framing, mut tile_framing_defect) = (Vec::new(), None);
        if let (Some(hb), Some(ps)) = (s.header_bytes, s.payload_size)
            && s.tg_end >= s.tg_start
        {
            let count = u64::from(s.tg_end - s.tg_start) + 1;
            let tsb = match tile_info.tile_size_bytes {
                Some(t) if (1..=4).contains(&t) => Some(t),
                None if count == 1 => Some(1),
                _ => None,
            };
            if let Some(tsb) = tsb {
                let start = usize::try_from(hb).unwrap_or(usize::MAX);
                let end = usize::try_from(hb.saturating_add(ps)).unwrap_or(usize::MAX);
                if let Some(region) = obu.payload.get(start..end.min(obu.payload.len())) {
                    let framing =
                        parse_tile_group_framing(region, s.tg_start, s.tg_end, tsb, false);
                    tile_framing = framing
                        .tiles
                        .iter()
                        .map(|t| {
                            jobj! {
                                "tile_num": t.tile_num, ?"size_field_offset": t.size_field_offset,
                                "tile_data_offset": t.tile_data_offset, "tile_size": t.tile_size
                            }
                        })
                        .collect();
                    tile_framing_defect = framing.defect.map(TileFramingDefect::label);
                }
            }
        }
        Some(jobj! {
            "payload_kind": "tile_group_structure", "num_tiles": layout.num_tiles,
            "tile_start_and_end_present_flag": s.tile_start_and_end_present_flag,
            "tg_start": s.tg_start, "tg_end": s.tg_end, "status": s.outcome.label(),
            ?"header_bytes": s.header_bytes, ?"payload_size": s.payload_size,
            [@]"tile_framing": tile_framing, ?"tile_framing_defect": tile_framing_defect
        })
    })
    .flatten();
    (Some(frame_header_core_view(&core)), tile_view)
}

fn frame_header_copy_view(
    obu: &ObuEnvelope<'_>,
    prefix: Option<FramePayloadPrefix>,
) -> Option<JsonObj> {
    let Some(FramePayloadPrefix::TileGroup(g)) = prefix else {
        return None;
    };
    if g.is_first_tile_group || !g.frame_header_present_flag {
        return None;
    }
    Some(jobj! {
        "payload_kind": "frame_header_copy",
        "copy_region_start_byte": obu.payload_offset().saturating_add(g.consumed_bits / 8).get(),
        "copy_region_start_bit": (g.consumed_bits % 8) as u8,
        "compared": false
    })
}

fn frame_header_core_view(core: &FrameHeaderCore) -> JsonObj {
    jobj! {
        "payload_kind": "frame_header_core", "status": core.status.label(),
        "cur_mfh_id": core.cur_mfh_id.get(), ?"seq_header_id": core.seq_header_id_in_frame_header,
        ?"show_existing_frame": core.show_existing_frame,
        ?"frame_type": core.frame_type.map(FrameType::label), ?"frame_is_intra": core.frame_is_intra,
        ?"immediate_output_frame": core.immediate_output_frame,
        ?"implicit_output_frame": core.implicit_output_frame,
        ?"order_hint_lsb": core.order_hint_lsb, ?"refresh_frame_flags": core.refresh_frame_flags,
        ?@"frame_size": core.frame_size, ?"bridge_frame_ref_idx": core.bridge_frame_ref_idx,
        ?"frame_to_show_map_idx": core.frame_to_show_map_idx,
        ?@"tile_layout": core.tile_info.as_ref().map(|t| jobj! {
            "reuse_tile_info": t.reuse_tile_info, "tile_cols": t.tile_cols, "tile_rows": t.tile_rows,
            "tile_cols_log2": t.tile_cols_log2, "tile_rows_log2": t.tile_rows_log2,
            "context_update_tile_id": t.context_update_tile_id, ?"tile_size_bytes": t.tile_size_bytes
        }),
        ?@"quantization": core.quantization_params,
        ?@"segmentation": core.segmentation_params.as_ref().map(|p| {
            let feats: Vec<_> = p.features.iter().enumerate().flat_map(|(sid, lvls)| {
                lvls.iter()
                    .enumerate()
                    .filter(|&(_, v)| v.enabled)
                    .map(move |(f, v)| jobj! { "segment_id": sid as u8, "feature": f as u8, "data": v.data })
            }).collect();
            jobj! {
                "segmentation_enabled": p.segmentation_enabled, "reuse_seg_info": p.reuse_seg_info,
                "segmentation_update_map": p.segmentation_update_map,
                "segmentation_temporal_update": p.segmentation_temporal_update,
                "seg_id_pre_skip": p.seg_id_pre_skip, "last_active_seg_id": p.last_active_seg_id,
                @"enabled_features": feats
            }
        }),
        ?@"qm_params": core.setup_qm_params.as_ref().map(|p| {
            let n = if p.using_qmatrix { usize::from(p.pic_qm_num_minus_1) + 1 } else { 0 };
            jobj! {
                "using_qmatrix": p.using_qmatrix, "pic_qm_num_minus_1": p.pic_qm_num_minus_1,
                @"levels": p.levels[..n].to_vec()
            }
        }),
        ?@"delta_q": core.delta_q_params,
        ?@"lossless": core.lossless_info.as_ref().map(|l| jobj! {
            "coded_lossless": l.coded_lossless, "has_lossless_segment": l.has_lossless_segment,
            "allow_tcq": l.allow_tcq, "allow_parity_hiding": l.allow_parity_hiding
        }),
        ?@"deblocking": core.deblocking_filter_params.as_ref().map(|d| jobj! {
            "apply_deblocking_filter": d.apply_deblocking_filter,
            "df_delta_q_present": d.df_delta_q_present, "df_delta_q": d.df_delta_q
        }),
        ?@"gdf": core.gdf_params, ?@"cdef": core.cdef_params,
        ?@"lr": core.lr_params.as_ref().map(|p| {
            let planes: Vec<_> = p.planes.iter().map(|pl| jobj! {
                "restoration_type": pl.restoration_type.label(),
                "frame_filters_on": pl.frame_filters_on, ?"num_filter_classes": pl.num_filter_classes,
                ?@"frame_filter_bank": pl.frame_filter_bank.map(Box::new)
            }).collect();
            jobj! { "uses_lr": p.uses_lr, "loop_restoration_size": p.loop_restoration_size, [@]"planes": planes }
        }),
        ?@"ccso": core.ccso_params.as_ref().map(|p| {
            let planes: Vec<_> = p.planes.iter().map(|pl| jobj! {
                "ccso_planes": pl.ccso_planes, ?"ccso_ref_idx": pl.ccso_ref_idx,
                ?"ccso_bo_only": pl.ccso_bo_only, ?"ccso_scale_idx": pl.ccso_scale_idx,
                ?"ccso_quant_idx": pl.ccso_quant_idx, ?"ccso_ext_filter": pl.ccso_ext_filter,
                ?"ccso_edge_clf": pl.ccso_edge_clf, ?"ccso_max_band_log2": pl.ccso_max_band_log2,
                []"ccso_offset_idx": &pl.ccso_offset_idx
            }).collect();
            jobj! { ?"ccso_frame_flag": p.ccso_frame_flag, [@]"planes": planes }
        }),
        ?@"intra_tail": core.intra_tail.as_ref().map(|t| jobj! {
            "tx_mode": t.tx_mode.label(), "reference_select": t.reference_select,
            "skip_mode_present": t.skip_mode_present, "allow_bawp": t.allow_bawp,
            "allow_warpmv_mode": t.allow_warpmv_mode, "reduced_tx_set": t.reduced_tx_set,
            "use_global_motion": t.use_global_motion, @"film_grain": t.film_grain
        }),
        ?@"sef_film_grain": core.sef_film_grain,
        ?"sef_trailing_bits": core.sef_trailing_bits.map(SefTrailingBits::label),
        ?@"inter": core.inter.as_ref().map(|i| jobj! {
            ?"stop": i.stop.map(InterStop::label),
            ?"signal_primary_ref_frame": i.signal_primary_ref_frame,
            ?"disable_cross_frame_cdf_init": i.disable_cross_frame_cdf_init,
            ?"primary_ref_frame": i.primary_ref_frame,
            ?"bridge_frame_overwrite_flag": i.bridge_frame_overwrite_flag,
            ?"explicit_ref_frame_map": i.explicit_ref_frame_map,
            ?"num_total_refs": i.num_total_refs, []"ref_frame_idx": &i.ref_frame_idx,
            ?@"frame_size": i.frame_size, ?"use_bru": i.use_bru, ?"bru_ref": i.bru_ref,
            ?"bru_inactive": i.bru_inactive, ?"use_ref_frame_mvs": i.use_ref_frame_mvs,
            ?"tmvp_sample_step_minus_1": i.tmvp_sample_step_minus_1,
            ?"tip_frame_mode": i.tip_frame_mode.map(TipFrameMode::label),
            ?"max_drl_bits_minus_1": i.max_drl_bits_minus_1,
            ?"mv_precision": i.mv_precision.map(MvPrecision::label),
            ?"interpolation_filter": i.interpolation_filter.map(InterpolationFilter::label),
            ?"frame_enabled_motion_modes": i.frame_enabled_motion_modes.map(|m| m.to_vec()),
            ?"disable_cdf_update": i.disable_cdf_update,
            "has_invalid_ref_frame_idx": i.has_invalid_ref_frame_idx
        }),
        "consumed_bits": core.consumed_bits
    }
}

fn inspect_payload_status(
    payload: &splot_core::error::Result<PayloadStatus<'_, ParsedObu>>,
) -> JsonObj {
    let (status, syntax, feature, blocked_on, error) = match payload {
        Ok(PayloadStatus::Parsed(p)) => (
            "parsed",
            Some(p.syntax_name()),
            Some(p.feature_id()),
            None,
            None,
        ),
        Ok(PayloadStatus::Opaque(_)) => ("opaque", None, None, None, None),
        Ok(PayloadStatus::PrefixParsed {
            prefix,
            blocked_on,
            feature,
        }) => (
            "prefix_parsed_awaiting_state",
            Some(prefix.label()),
            Some(*feature),
            Some(*blocked_on),
            None,
        ),
        Ok(PayloadStatus::Unimplemented { feature, .. }) => {
            ("unimplemented", None, Some(*feature), None, None)
        }
        Err(e) => (
            "invalid",
            None,
            Some("AV2-5.2.1-OBU-DISPATCH"),
            None,
            Some(e.to_string()),
        ),
    };
    jobj! { "status": status, ?"syntax": syntax, ?"feature": feature, ?"blocked_on": blocked_on, ?"error": error }
}

pub(crate) fn run(args: &InspectArgs) -> Result<ExitCode> {
    let data = read_input(&args.input)?;
    let parsed = parse_bitstream_partial(&data);
    if args.json {
        let mut out = BufWriter::new(io::stdout().lock());
        serde_json::to_writer_pretty(&mut out, &InspectRecords(&parsed))
            .context("failed to serialize inspection")?;
        writeln!(out)?;
        out.flush()?;
    } else {
        print_human(&parsed, args.headers)?;
    }
    Ok(ExitCode::from(u8::from(print_parse_issues(&parsed))))
}

struct InspectRecords<'a>(&'a ParsedBitstream<'a>);

impl Serialize for InspectRecords<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq as _;
        let mut sequences: [Option<Box<SequenceHeader>>; MAX_SEQ_NUM as usize] = Default::default();
        let mut multi_frame_headers: [Option<Box<MultiFrameHeaderRecord>>; MAX_MFH_NUM as usize] =
            Default::default();
        let mut index = 0usize;
        match self.0 {
            ParsedBitstream::AnnexB(parsed) => {
                let mut seq = serializer.serialize_seq(Some(parsed.obus.len()))?;
                for obu in &parsed.obus {
                    seq.serialize_element(&inspect_record(
                        index,
                        obu,
                        &mut sequences,
                        &mut multi_frame_headers,
                        None,
                        None,
                    ))?;
                    index += 1;
                }
                seq.end()
            }
            ParsedBitstream::Ivf(parsed) => {
                let total: usize = parsed.frames.iter().map(|f| f.obus.len()).sum();
                let mut seq = serializer.serialize_seq(Some(total))?;
                for frame in &parsed.frames {
                    for obu in &frame.obus {
                        seq.serialize_element(&inspect_record(
                            index,
                            obu,
                            &mut sequences,
                            &mut multi_frame_headers,
                            parsed.header,
                            Some(frame.frame),
                        ))?;
                        index += 1;
                    }
                }
                seq.end()
            }
        }
    }
}

fn print_human(parsed: &ParsedBitstream<'_>, headers_only: bool) -> io::Result<()> {
    let mut out = BufWriter::new(io::stdout().lock());
    if let ParsedBitstream::Ivf(parsed) = parsed
        && let Some(h) = parsed.header
    {
        writeln!(
            out,
            "IVF fourcc={} {}x{} timebase={}/{} declared_frames={}",
            fourcc_string(h.fourcc),
            h.width,
            h.height,
            h.timebase_numerator,
            h.timebase_denominator,
            h.frame_count
        )?;
    }
    match parsed {
        ParsedBitstream::AnnexB(p) => {
            print_obus(&mut out, p.obus.len(), p.obus.iter(), headers_only)?;
        }
        ParsedBitstream::Ivf(p) => print_obus(
            &mut out,
            p.frames.iter().map(|f| f.obus.len()).sum(),
            p.frames.iter().flat_map(|f| f.obus.iter()),
            headers_only,
        )?,
    }
    out.flush()
}

fn print_obus<'data>(
    out: &mut impl io::Write,
    count: usize,
    obus: impl Iterator<Item = &'data ObuEnvelope<'data>>,
    headers_only: bool,
) -> io::Result<()> {
    writeln!(out, "{count} OBU(s)")?;
    for (index, obu) in obus.enumerate() {
        let h = &obu.header;
        writeln!(
            out,
            "OBU #{index}  @byte {}  size={}  type={}({})  ext={}  tlayer={} mlayer={} xlayer={}",
            obu.offset,
            obu.size,
            h.obu_type.spec_name(),
            h.obu_type.raw(),
            h.has_header_extension,
            h.temporal_layer_id.get(),
            h.embedded_layer_id.get(),
            h.extended_layer_id.get(),
        )?;
        if !headers_only {
            writeln!(out, "        payload: {} byte(s)", obu.payload.len())?;
        }
    }
    Ok(())
}

fn print_parse_issues(parsed: &ParsedBitstream<'_>) -> bool {
    let mut failed = false;
    let mut err = io::stderr().lock();
    match parsed {
        ParsedBitstream::AnnexB(p) => {
            if let Some(e) = &p.error {
                let _ = writeln!(err, "error: failed to parse remainder of bitstream: {e}");
                failed = true;
            }
        }
        ParsedBitstream::Ivf(p) => {
            for frame in &p.frames {
                if let Some(e) = &frame.error {
                    let _ = writeln!(
                        err,
                        "error: failed to parse IVF frame {} payload: {e}",
                        frame.frame.index
                    );
                    failed = true;
                }
            }
            for w in &p.warnings {
                let _ = writeln!(err, "warning: {}: {w}", w.rule_id());
            }
            if let Some(e) = &p.error {
                let _ = writeln!(err, "error: failed to parse IVF container: {e}");
                failed = true;
            }
        }
    }
    failed
}
