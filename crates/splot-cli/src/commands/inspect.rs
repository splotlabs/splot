// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `splot inspect` — print OBUs and headers from a bitstream.

use std::fs::File;
use std::io::{self, BufRead as _, BufReader, BufWriter, Read, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context as _, Result};
use clap::Args;
use serde::ser::SerializeSeq as _;
use serde::{Serialize, Serializer};
use splot_core::bitio::BitReader;
use splot_core::headers::frame::{
    CdefParams, DeltaQParams, FilmGrainConfig, FrameHeaderCore, FrameHeaderParseStatus, FrameSize,
    FrameType, GdfParams, InterStop, InterpolationFilter, MvPrecision, QmSetLevels,
    QuantizationParams, SefTrailingBits, TipFrameMode, WienerNsFrameFilterBank,
    init_core_from_prefix,
};
use splot_core::headers::sequence::SequenceHeaderId;
use splot_core::headers::tile_group::{
    TileFramingDefect, TileGroupLayout, parse_tile_group_framing, parse_tile_group_structure,
};
use splot_core::ivf::IVF_FRAME_HEADER_SIZE;
use splot_core::obu::{FramePayloadPrefix, ObuHeader, ObuPayload, ParsedObu, PayloadStatus};
use splot_parser::{FramingError, IvfRecord, Obu, ObuFacts, Parser, Unit, UnitReader};

use crate::commands::atlas::AtlasSegmentView;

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
        #[derive(Serialize)]
        #[serde(untagged)]
        enum JVal { $($var($ty)),* }
        $(impl From<$ty> for JVal { fn from(v: $ty) -> Self { Self::$var(v) } })*
    };
}

jval_enum!(
    Leaf(serde_json::Value),
    Label(&'static str),
    Obj(JsonObj),
    Arr(Vec<JsonObj>),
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

struct JsonObj(Vec<(&'static str, JVal)>);
impl Serialize for JsonObj {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.collect_map(self.0.iter().map(|(k, v)| (*k, v)))
    }
}
impl JsonObj {
    fn set(&mut self, k: &'static str, v: impl Serialize) {
        if let Ok(val) = serde_json::to_value(v) {
            self.0.push((k, JVal::Leaf(val)));
        }
    }
}

macro_rules! jpush {
    ($o:ident;) => {};
    ($o:ident; $k:literal: $v:expr $(, $($r:tt)*)?) => { $o.set($k, $v); jpush!($o; $($($r)*)?); };
    ($o:ident; ? $k:literal: $v:expr $(, $($r:tt)*)?) => { if let Some(v) = $v { $o.set($k, v); } jpush!($o; $($($r)*)?); };
    ($o:ident; @ $k:literal: $v:expr $(, $($r:tt)*)?) => { $o.0.push(($k, ($v).into())); jpush!($o; $($($r)*)?); };
    ($o:ident; ?@ $k:literal: $v:expr $(, $($r:tt)*)?) => { if let Some(v) = $v { $o.0.push(($k, v.into())); } jpush!($o; $($($r)*)?); };
    ($o:ident; [] $k:literal: $v:expr $(, $($r:tt)*)?) => { let v = $v; if !v.is_empty() { $o.set($k, v); } jpush!($o; $($($r)*)?); };
    ($o:ident; [@] $k:literal: $v:expr $(, $($r:tt)*)?) => { let v = $v; if !v.is_empty() { $o.0.push(($k, v.into())); } jpush!($o; $($($r)*)?); };
}
macro_rules! jobj { ($($tt:tt)*) => {{ let mut o = JsonObj(Vec::new()); jpush!(o; $($tt)*); o }}; }

fn payload_status_view(payload: &splot_core::error::Result<ObuPayload<'_>>) -> JsonObj {
    match payload {
        Err(e)
        | Ok(ObuPayload {
            tail: Some(Err(e)), ..
        }) => {
            jobj! { @"status": "invalid", @"feature": "AV2-5.2.1-OBU-DISPATCH", "error": e.to_string() }
        }
        Ok(ObuPayload { syntax, .. }) => match syntax {
            PayloadStatus::Parsed(ParsedObu::SequenceHeader(seq))
                if let Some(feature) = seq.unimplemented_at =>
            {
                jobj! { @"status": "unimplemented", @"feature": feature }
            }
            PayloadStatus::Parsed(p) => {
                jobj! { @"status": "parsed", @"syntax": p.syntax_name(), @"feature": p.feature_id() }
            }
            PayloadStatus::Opaque(_) => jobj! { @"status": "opaque" },
            PayloadStatus::PrefixParsed {
                prefix,
                blocked_on,
                feature,
            } => {
                jobj! { @"status": "prefix_parsed_awaiting_state", @"syntax": prefix.label(), @"feature": *feature, @"blocked_on": *blocked_on }
            }
            PayloadStatus::Unimplemented { feature, .. } => {
                jobj! { @"status": "unimplemented", @"feature": *feature }
            }
        },
    }
}

fn inspect_record(
    index: usize,
    obu: &Obu<'_>,
    facts: &ObuFacts<'_>,
    record: Option<IvfRecord>,
) -> JsonObj {
    let activation_only;
    let core = match facts.frame.as_ref().map(|frame| &frame.header) {
        Some(Some(header)) => header.as_deref().ok(),
        Some(None) => {
            activation_only = activation_fields(obu, facts);
            activation_only.as_ref()
        }
        None => None,
    };
    let (prefix, syntax) = match facts.payload.as_ref().map(|payload| &payload.syntax) {
        Ok(PayloadStatus::PrefixParsed { prefix, .. }) => (Some(prefix), None),
        Ok(PayloadStatus::Parsed(parsed)) => (None, inspect_syntax(parsed)),
        _ => (None, None),
    };
    let mut obj = jobj! {
        "index": index, "byte_offset": obu.offset.get(), "size": obu.size, "payload_len": obu.payload.len(),
        ?@"ivf_header": record.map(|IvfRecord { header: h, .. }| jobj! {
            "fourcc": fourcc_string(h.fourcc), "width": h.width, "height": h.height,
            "timebase_denominator": h.timebase_denominator, "timebase_numerator": h.timebase_numerator,
            "declared_frame_count": h.frame_count
        }),
        ?@"ivf_frame": record.map(|r| jobj! {
            "index": r.index, "header_offset": r.offset.get() - IVF_FRAME_HEADER_SIZE as u64,
            "payload_offset": r.offset.get(), "size": r.len, "pts": r.pts
        }),
        @"payload_status": payload_status_view(&facts.payload)
    };
    if let Some((k, v)) = syntax {
        obj.0.push((k, v));
    }
    let copy_view = match prefix {
        Some(FramePayloadPrefix::TileGroup(g))
            if !g.is_first_tile_group && g.frame_header_present_flag =>
        {
            Some(jobj! {
                @"payload_kind": "frame_header_copy",
                "copy_region_start_byte": obu.payload_offset().saturating_add(g.consumed_bits / 8).get(),
                "copy_region_start_bit": (g.consumed_bits % 8) as u8, "compared": false
            })
        }
        _ => None,
    };
    jpush!(obj;
        ?@"frame_header_prefix": facts.frame_header_prefix().map(|p| jobj! {
            @"payload_kind": "frame_header_prefix", @"prefix_status": "activation_fields_only",
            "cur_mfh_id": p.cur_mfh_id.get(), ?"seq_header_id_in_frame_header": p.seq_header_id_in_frame_header,
            ?"referenced_sequence_header_id": p.referenced_sequence_header_id.map(SequenceHeaderId::get),
            "is_key_frame": p.is_key_frame, "is_bridge": p.is_bridge, "is_regular": p.is_regular
        }),
        ?@"frame_header_core": core.map(frame_header_core_view), ?@"frame_header_copy": copy_view,
        ?@"tile_group_structure": core.and_then(|core| tile_group_view(obu, core)), @"header": obu.header
    );
    obj
}

/// The frame header of an OBU whose sequence header is not available.
fn activation_fields(obu: &Obu<'_>, facts: &ObuFacts<'_>) -> Option<FrameHeaderCore> {
    let Ok(PayloadStatus::PrefixParsed { prefix, .. }) = facts.payload.as_ref().map(|p| &p.syntax)
    else {
        return None;
    };
    let (prefix, bits) = prefix.frame_header()?;
    let mut core = init_core_from_prefix(prefix, obu.header.obu_type, false);
    core.consumed_bits = bits - u64::from(obu.header.obu_type.is_tile_group());
    Some(core)
}

fn inspect_syntax(parsed: &ParsedObu) -> Option<(&'static str, JVal)> {
    let pair = |k, v: JsonObj| Some((k, JVal::Obj(v)));
    match parsed {
        ParsedObu::SequenceHeader(seq) => {
            let g = &seq.general;
            pair(
                "sequence_header",
                jobj! {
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
                },
            )
        }
        ParsedObu::AtlasSegment(a) => Some((
            "atlas_segment",
            JVal::Atlas(Box::new(AtlasSegmentView::new(a.as_ref().clone()))),
        )),
        ParsedObu::BufferRemovalTiming(brt) => {
            let ops = brt.ops_reference();
            pair(
                "buffer_removal_timing",
                jobj! {
                    "ops_dependent": brt.is_ops_dependent(),
                    ?"br_ops_id": ops.map(|(id, _)| id), ?"br_ops_cnt": ops.map(|(_, c)| c),
                    ?"op_count": ops.map(|_| brt.op_timings().len()), ?"br_time": brt.extended_layer_time()
                },
            )
        }
        ParsedObu::OperatingPointSet(ops) => pair(
            "operating_point_set",
            jobj! {
                "xlayer_id": ops.xlayer_id.get(), "is_global": ops.is_global(), "reset_flag": ops.reset_flag,
                "ops_id": ops.ops_id, "ops_cnt": ops.ops_cnt, "payload_count": ops.payloads.len(),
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
                jobj! { "qm_bit_map": qm.qm_bit_map, "num_planes": qm.num_planes, "is_reset": qm.is_reset(), @"levels": levels },
            )
        }
        ParsedObu::FilmGrain(fg) => {
            let models: Vec<_> = fg.models.iter().map(|u| jobj! {
                "slot": u.slot, "chroma_scaling_from_luma": u.model.chroma_scaling_from_luma,
                "num_y_points": u.model.num_y_points, "num_cb_points": u.model.num_cb_points,
                "num_cr_points": u.model.num_cr_points, "ar_coeff_lag": u.model.ar_coeff_lag,
                "overlap_flag": u.model.overlap_flag, "clip_to_restricted_range": u.model.clip_to_restricted_range,
                "film_grain_block_size": u.model.film_grain_block_size
            }).collect();
            let slots: Vec<u8> = fg.models.iter().map(|u| u.slot).collect();
            pair(
                "film_grain",
                jobj! { "fgm_update_flags": fg.update_flags, "fgm_chroma_idc": fg.chroma_idc, "monochrome": fg.monochrome, "updated_slots": slots, @"models": models },
            )
        }
        ParsedObu::ContentInterpretation(ci) => pair(
            "content_interpretation",
            jobj! {
                "scan_type_idc": ci.scan_type_idc.get(), "color_description_present": ci.color_description.is_some(),
                "chroma_sample_position_present": ci.chroma_sample_position.is_some(),
                "aspect_ratio_info_present": ci.aspect_ratio.is_some(), "timing_info_present": ci.timing_info.is_some(),
                "reserved_2bit": ci.reserved_2bit
            },
        ),
        ParsedObu::Padding(p) => pair(
            "padding",
            jobj! { "padding_len": p.padding_len, "trailing_len": p.trailing_len },
        ),
        ParsedObu::MetadataShort(m) => pair(
            "metadata_short",
            jobj! {
                "is_suffix": m.metadata_is_suffix, "layer_idc": m.muh_layer_idc, "cancel": m.muh_cancel_flag,
                "persistence_idc": m.muh_persistence_idc, "metadata_type": m.metadata_type.value(),
                "metadata_type_name": m.metadata_type.spec_name(),
                ?@"unit": m.unit.as_ref().map(|u| jobj! { "metadata_type": u.metadata_type.value(), "metadata_type_name": u.metadata_type.spec_name(), "payload_size": u.payload_size })
            },
        ),
        ParsedObu::MetadataGroup(g) => {
            let units: Vec<_> = g.units.iter().map(|u| jobj! {
                "metadata_type": u.metadata_type.value(), "metadata_type_name": u.metadata_type.spec_name(),
                "cancel": u.muh_cancel_flag, ?"payload_size": u.muh_payload_size, ?"layer_idc": u.muh_layer_idc
            }).collect();
            pair(
                "metadata_group",
                jobj! { "is_suffix": g.metadata_is_suffix, "necessity_idc": g.metadata_necessity_idc, "application_id": g.metadata_application_id, "unit_count": g.units.len(), @"units": units },
            )
        }
        _ => None,
    }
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

fn tile_group_view(obu: &Obu<'_>, core: &FrameHeaderCore) -> Option<JsonObj> {
    if !obu.header.obu_type.is_tile_group()
        || core.status != FrameHeaderParseStatus::IntraHeaderComplete
        || core.frame_is_intra != Some(true)
    {
        return None;
    }
    let tile_info = core.tile_info.as_ref()?;
    let layout = TileGroupLayout::from(tile_info);
    let mut reader = BitReader::new(obu.payload, obu.payload_offset());
    reader.skip_bits(core.consumed_bits + 1).ok()?;
    let s = parse_tile_group_structure(&mut reader, layout, obu.payload.len() as u64).ok()?;
    let (mut framing_vec, mut defect) = (Vec::new(), None);
    if let (Some(hb), Some(ps)) = (s.header_bytes, s.payload_size)
        && s.tg_end >= s.tg_start
    {
        let count = u64::from(s.tg_end - s.tg_start) + 1;
        let tsb = match tile_info.tile_size_bytes {
            Some(t) if (1..=4).contains(&t) => Some(t),
            None if count == 1 => Some(1),
            _ => None,
        };
        if let Some(tsb) = tsb
            && let Some(region) = obu.payload.get(
                usize::try_from(hb).unwrap_or(usize::MAX)
                    ..usize::try_from(hb.saturating_add(ps))
                        .unwrap_or(usize::MAX)
                        .min(obu.payload.len()),
            )
        {
            let framing = parse_tile_group_framing(region, s.tg_start, s.tg_end, tsb, false);
            framing_vec = framing.tiles.iter().map(|t| jobj! { "tile_num": t.tile_num, ?"size_field_offset": t.size_field_offset, "tile_data_offset": t.tile_data_offset, "tile_size": t.tile_size }).collect();
            defect = framing.defect.map(TileFramingDefect::label);
        }
    }
    Some(jobj! {
        @"payload_kind": "tile_group_structure", "num_tiles": layout.num_tiles,
        "tile_start_and_end_present_flag": s.tile_start_and_end_present_flag,
        "tg_start": s.tg_start, "tg_end": s.tg_end, @"status": s.outcome.label(),
        ?"header_bytes": s.header_bytes, ?"payload_size": s.payload_size,
        [@]"tile_framing": framing_vec, ?"tile_framing_defect": defect
    })
}

fn frame_header_core_view(core: &FrameHeaderCore) -> JsonObj {
    jobj! {
        @"payload_kind": "frame_header_core", @"status": core.status.label(),
        "cur_mfh_id": core.cur_mfh_id.get(), ?"seq_header_id": core.seq_header_id_in_frame_header,
        ?"show_existing_frame": core.show_existing_frame,
        ?@"frame_type": core.frame_type.map(FrameType::label), ?"frame_is_intra": core.frame_is_intra,
        ?"immediate_output_frame": core.immediate_output_frame, ?"implicit_output_frame": core.implicit_output_frame,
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
                lvls.iter().enumerate().filter(|&(_, v)| v.enabled)
                    .map(move |(f, v)| jobj! { "segment_id": sid as u8, "feature": f as u8, "data": v.data })
            }).collect();
            jobj! {
                "segmentation_enabled": p.segmentation_enabled, "reuse_seg_info": p.reuse_seg_info,
                "segmentation_update_map": p.segmentation_update_map, "segmentation_temporal_update": p.segmentation_temporal_update,
                "seg_id_pre_skip": p.seg_id_pre_skip, "last_active_seg_id": p.last_active_seg_id, @"enabled_features": feats
            }
        }),
        ?@"qm_params": core.setup_qm_params.as_ref().map(|p| {
            let n = if p.using_qmatrix { usize::from(p.pic_qm_num_minus_1) + 1 } else { 0 };
            jobj! { "using_qmatrix": p.using_qmatrix, "pic_qm_num_minus_1": p.pic_qm_num_minus_1, @"levels": p.levels[..n].to_vec() }
        }),
        ?@"delta_q": core.delta_q_params,
        ?@"lossless": core.lossless_info.as_ref().map(|l| jobj! {
            "coded_lossless": l.coded_lossless, "has_lossless_segment": l.has_lossless_segment,
            "allow_tcq": l.allow_tcq, "allow_parity_hiding": l.allow_parity_hiding
        }),
        ?@"deblocking": core.deblocking_filter_params.as_ref().map(|d| jobj! {
            "apply_deblocking_filter": d.apply_deblocking_filter, "df_delta_q_present": d.df_delta_q_present, "df_delta_q": d.df_delta_q
        }),
        ?@"gdf": core.gdf_params, ?@"cdef": core.cdef_params,
        ?@"lr": core.lr_params.as_ref().map(|p| {
            let planes: Vec<_> = p.planes.iter().map(|pl| jobj! {
                @"restoration_type": pl.restoration_type.label(), "frame_filters_on": pl.frame_filters_on,
                ?"num_filter_classes": pl.num_filter_classes, ?@"frame_filter_bank": pl.frame_filter_bank.map(Box::new)
            }).collect();
            jobj! { "uses_lr": p.uses_lr, "loop_restoration_size": p.loop_restoration_size, [@]"planes": planes }
        }),
        ?@"ccso": core.ccso_params.as_ref().map(|p| {
            let planes: Vec<_> = p.planes.iter().map(|pl| jobj! {
                "ccso_planes": pl.ccso_planes, ?"ccso_ref_idx": pl.ccso_ref_idx, ?"ccso_bo_only": pl.ccso_bo_only,
                ?"ccso_scale_idx": pl.ccso_scale_idx, ?"ccso_quant_idx": pl.ccso_quant_idx, ?"ccso_ext_filter": pl.ccso_ext_filter,
                ?"ccso_edge_clf": pl.ccso_edge_clf, ?"ccso_max_band_log2": pl.ccso_max_band_log2, []"ccso_offset_idx": &pl.ccso_offset_idx
            }).collect();
            jobj! { ?"ccso_frame_flag": p.ccso_frame_flag, [@]"planes": planes }
        }),
        ?@"intra_tail": core.intra_tail.as_ref().map(|t| jobj! {
            @"tx_mode": t.tx_mode.label(), "reference_select": t.reference_select, "skip_mode_present": t.skip_mode_present,
            "allow_bawp": t.allow_bawp, "allow_warpmv_mode": t.allow_warpmv_mode, "reduced_tx_set": t.reduced_tx_set,
            "use_global_motion": t.use_global_motion, @"film_grain": t.film_grain
        }),
        ?@"sef_film_grain": core.sef_film_grain,
        ?@"sef_trailing_bits": core.sef_trailing_bits.map(SefTrailingBits::label),
        ?@"inter": core.inter.as_ref().map(|i| jobj! {
            ?@"stop": i.stop.map(InterStop::label), ?"signal_primary_ref_frame": i.signal_primary_ref_frame,
            ?"disable_cross_frame_cdf_init": i.disable_cross_frame_cdf_init, ?"primary_ref_frame": i.primary_ref_frame,
            ?"bridge_frame_overwrite_flag": i.bridge_frame_overwrite_flag, ?"explicit_ref_frame_map": i.explicit_ref_frame_map,
            ?"num_total_refs": i.num_total_refs, []"ref_frame_idx": i.ref_frame_idx.as_slice(),
            ?@"frame_size": i.frame_size, ?"use_bru": i.use_bru, ?"bru_ref": i.bru_ref, ?"bru_inactive": i.bru_inactive,
            ?"use_ref_frame_mvs": i.use_ref_frame_mvs, ?"tmvp_sample_step_minus_1": i.tmvp_sample_step_minus_1,
            ?@"tip_frame_mode": i.tip_frame_mode.map(TipFrameMode::label), ?"max_drl_bits_minus_1": i.max_drl_bits_minus_1,
            ?@"mv_precision": i.mv_precision.map(MvPrecision::label),
            ?@"interpolation_filter": i.interpolation_filter.map(InterpolationFilter::label),
            ?"frame_enabled_motion_modes": i.frame_enabled_motion_modes, ?"disable_cdf_update": i.disable_cdf_update,
            "has_invalid_ref_frame_idx": i.has_invalid_ref_frame_idx
        }),
        "consumed_bits": core.consumed_bits
    }
}

pub(crate) fn run(args: &InspectArgs) -> Result<ExitCode> {
    let failed_to_read = || format!("failed to read input file: {}", args.input.display());
    let mut input = BufReader::new(File::open(&args.input).with_context(failed_to_read)?);
    input.fill_buf().with_context(failed_to_read)?;
    let mut reader = UnitReader::with_max_unit_bytes(input, usize::MAX);
    let mut out = BufWriter::new(io::stdout().lock());
    let issues = if args.json {
        let mut parser = Parser::new();
        parser.accept_invalid_payload_ends();
        let mut json = serde_json::Serializer::pretty(&mut out);
        let mut records = json.serialize_seq(None)?;
        let issues = visit_obus(&mut reader, failed_to_read, |index, obu, record| {
            let facts = parser.observe(obu);
            let record = inspect_record(index, obu, &facts, record);
            records
                .serialize_element(&record)
                .context("failed to serialize inspection")
        })?;
        records.end()?;
        writeln!(out)?;
        issues
    } else {
        let (mut count, mut text) = (0, Vec::new());
        let issues = visit_obus(&mut reader, failed_to_read, |index, obu, _| {
            count = index + 1;
            print_obu(&mut text, index, obu, args.headers)?;
            Ok(())
        })?;
        if let Some(h) = reader.ivf_header() {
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
        writeln!(out, "{count} OBU(s)")?;
        out.write_all(&text)?;
        issues
    };
    out.flush()?;
    let mut err = io::stderr().lock();
    for issue in &issues {
        let _ = writeln!(err, "error: {issue}");
    }
    if let Some(warning) = reader.ivf_warning() {
        let _ = writeln!(err, "warning: {}: {warning}", warning.rule_id());
    }
    Ok(ExitCode::from(u8::from(!issues.is_empty())))
}

/// Calls `visit` with the index, the OBU and the IVF record of each OBU in input order. Returns
/// the parse failures.
fn visit_obus<R: Read>(
    reader: &mut UnitReader<R>,
    failed_to_read: impl Fn() -> String,
    mut visit: impl FnMut(usize, &Obu<'_>, Option<IvfRecord>) -> Result<()>,
) -> Result<Vec<String>> {
    let (mut index, mut issues) = (0, Vec::new());
    let mut visit_unit = |unit: Unit<'_>| {
        unit.obus().flatten().try_for_each(|obu| {
            visit(index, &obu, unit.record)?;
            index += 1;
            Ok::<_, anyhow::Error>(())
        })
    };
    loop {
        let error = match reader.next_unit() {
            Ok(Some(unit)) => {
                visit_unit(unit)?;
                continue;
            }
            Ok(None) => return Ok(issues),
            Err(error) => error,
        };
        let rejected = reader.valid_prefix();
        if let Some(unit) = rejected {
            visit_unit(unit)?;
        }
        issues.push(match (error, rejected.and_then(|unit| unit.record)) {
            (
                FramingError::Malformed { source, .. } | FramingError::Truncated { source, .. },
                Some(record),
            ) => format!(
                "failed to parse IVF frame {} payload: {source}",
                record.index
            ),
            (
                FramingError::Malformed { source, .. } | FramingError::Truncated { source, .. },
                None,
            ) => {
                format!("failed to parse remainder of bitstream: {source}")
            }
            (FramingError::Ivf(source), _) => format!("failed to parse IVF container: {source}"),
            (error, _) => return Err(error).with_context(failed_to_read),
        });
    }
}

fn print_obu(
    out: &mut impl io::Write,
    index: usize,
    obu: &Obu<'_>,
    headers_only: bool,
) -> io::Result<()> {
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
        h.extended_layer_id.get()
    )?;
    if !headers_only {
        writeln!(out, "        payload: {} byte(s)", obu.payload.len())?;
    }
    Ok(())
}
