// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The `layer_config_record_obu()` writer (AV2 v1.0.0 § 5.8,
//! `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-8`) — the inverse of
//! [`crate::headers::layer_config_record::parse_layer_config_record`].

use crate::headers::layer_config_record::{
    LayerConfigurationRecord, LcrEmbeddedLayerInfo, LcrGlobalInfo, LcrGlobalPayload, LcrLocalInfo,
    LcrRepInfo, LcrXlayerColorInfo, LcrXlayerInfo,
};
use crate::types::ExtendedLayerId;
use crate::write::bit_writer::BitWriter;
use crate::write::error::{WriteError, WriteResult};

const MAX_NUM_TLAYERS: u32 = 4;
const AUX_LAYER: u8 = 1;
const VIEW_EXPLICIT: u8 = 4;

const XLAYER_MAP_BITS: u32 = 31;

struct XlayerCtx {
    /// `isGlobal`: `true` for `lcr_global_payload()`, `false` for `lcr_local_info()`.
    is_global: bool,
    /// `lcr_global_atlas_id_present_flag` from `lcr_global_info()`.
    global_atlas_id_present: bool,
    /// `lcr_local_atlas_id_present_flag[xId]` from `lcr_local_info()`.
    local_atlas_id_present: bool,
}

impl XlayerCtx {
    const fn atlas_segment_present(&self) -> bool {
        if self.is_global {
            self.global_atlas_id_present
        } else {
            self.local_atlas_id_present
        }
    }
}

/// Writes a `layer_config_record_obu()` body (AV2 v1.0.0 § 5.8), the inverse of
/// [`crate::headers::layer_config_record::parse_layer_config_record`]. The OBU header and
/// the extensible OBU tail are the dispatch's job ([`crate::write::write_complete_obu`]);
/// this writes the typed body only.
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_layer_config_record(
    writer: &mut BitWriter,
    record: &LayerConfigurationRecord,
    obu_xlayer_id: ExtendedLayerId,
) -> WriteResult<()> {
    writer.draft_aligned(|scratch| match record {
        LayerConfigurationRecord::Global(info) => {
            if !obu_xlayer_id.is_global() {
                return Err(non_canonical("xlayer_scope"));
            }
            write_lcr_global_info(scratch, info)
        }
        LayerConfigurationRecord::Local(info) => {
            if obu_xlayer_id.is_global() {
                return Err(non_canonical("xlayer_scope"));
            }
            write_lcr_local_info(scratch, info, obu_xlayer_id)
        }
    })
}

fn write_lcr_global_info(scratch: &mut BitWriter, info: &LcrGlobalInfo) -> WriteResult<()> {
    let xlayer_ids = derive_xlayer_ids(info.xlayer_map);

    scratch.write_bits_u8(info.global_config_record_id, 3)?;
    scratch.write_bits(info.xlayer_map, XLAYER_MAP_BITS)?;
    scratch.write_flag(info.aggregate_info_present)?;
    scratch.write_flag(info.seq_ptl_info_present)?;
    scratch.write_flag(info.global_payload_present)?;
    scratch.write_flag(info.dependent_xlayers_flag)?;
    scratch.write_flag(info.global_atlas_id_present)?;
    scratch.write_bits_u8(info.global_purpose_id, 7)?;
    scratch.write_flag(info.doh_constraint_flag)?;
    scratch.write_flag(info.enforce_tile_alignment_flag)?;

    write_atlas_or_reserved_3bits(
        scratch,
        info.global_atlas_id_present,
        info.global_atlas_id,
        info.reserved_zero_3bits,
    )?;
    scratch.write_bits_u8(info.reserved_zero_5bits, 5)?;

    match (info.aggregate_info_present, &info.aggregate_info) {
        (true, Some(agg)) => crate::write::write_aggregate_info_fields(
            scratch,
            agg.config_idc,
            agg.aggregate_level_idx,
            agg.max_tier_flag,
            agg.max_interop,
        )?,
        (false, None) => {}
        _ => return Err(non_canonical("aggregate_info_gate")),
    }

    if info.seq_ptl_info_present {
        if info.seq_ptl_infos.len() != xlayer_ids.clone().count() {
            return Err(non_canonical("seq_ptl_info_count"));
        }
        for (ptl, xid) in info.seq_ptl_infos.iter().zip(xlayer_ids.clone()) {
            if ptl.xlayer_id != xid {
                return Err(non_canonical("seq_ptl_xlayer_id"));
            }
            crate::write::write_seq_ptl_fields(
                scratch,
                ptl.seq_profile_idc.get(),
                ptl.max_level_idx,
                ptl.tier_flag,
                ptl.max_mlayer_count,
                ptl.reserved_2bits,
            )?;
        }
    } else if !info.seq_ptl_infos.is_empty() {
        return Err(non_canonical("seq_ptl_info_count"));
    }

    if info.global_payload_present {
        if info.payloads.len() != xlayer_ids.clone().count() {
            return Err(non_canonical("payload_count"));
        }
        for (payload, xid) in info.payloads.iter().zip(xlayer_ids) {
            if payload.xlayer_id != xid {
                return Err(non_canonical("payload_xlayer_id"));
            }
            write_lcr_global_payload(
                scratch,
                payload,
                info.dependent_xlayers_flag,
                info.global_atlas_id_present,
            )?;
        }
    } else if !info.payloads.is_empty() {
        return Err(non_canonical("payload_count"));
    }

    Ok(())
}

fn write_lcr_local_info(
    scratch: &mut BitWriter,
    info: &LcrLocalInfo,
    obu_xlayer_id: ExtendedLayerId,
) -> WriteResult<()> {
    if info.xlayer_id != obu_xlayer_id.get() {
        return Err(non_canonical("local_xlayer_id"));
    }

    scratch.write_bits_u8(info.global_id, 3)?;
    scratch.write_bits_u8(info.local_id, 3)?;
    scratch.write_flag(info.profile_tier_level_info_present)?;
    scratch.write_flag(info.local_atlas_id_present)?;

    match (info.profile_tier_level_info_present, &info.seq_ptl_info) {
        (true, Some(ptl)) => {
            if ptl.xlayer_id != info.xlayer_id {
                return Err(non_canonical("local_ptl_xlayer_id"));
            }
            crate::write::write_seq_ptl_fields(
                scratch,
                ptl.seq_profile_idc.get(),
                ptl.max_level_idx,
                ptl.tier_flag,
                ptl.max_mlayer_count,
                ptl.reserved_2bits,
            )?;
        }
        (false, None) => {}
        _ => return Err(non_canonical("local_ptl_gate")),
    }

    write_atlas_or_reserved_3bits(
        scratch,
        info.local_atlas_id_present,
        info.local_atlas_id,
        info.reserved_zero_3bits,
    )?;
    scratch.write_bits_u8(info.reserved_zero_5bits, 5)?;

    let ctx = XlayerCtx {
        is_global: false,
        global_atlas_id_present: false,
        local_atlas_id_present: info.local_atlas_id_present,
    };
    write_lcr_xlayer_info(scratch, &info.xlayer_info, &ctx)
}

fn write_atlas_or_reserved_3bits(
    scratch: &mut BitWriter,
    present: bool,
    atlas_id: Option<u8>,
    reserved_zero_3bits: u8,
) -> WriteResult<()> {
    if present {
        let atlas_id = atlas_id.ok_or_else(|| non_canonical("global_atlas_id_gate"))?;
        if reserved_zero_3bits != 0 {
            return Err(non_canonical("atlas_reserved_3bits"));
        }
        scratch.write_bits_u8(atlas_id, 3)
    } else {
        if atlas_id.is_some() {
            return Err(non_canonical("global_atlas_id_gate"));
        }
        scratch.write_bits_u8(reserved_zero_3bits, 3)
    }
}

fn write_lcr_global_payload(
    scratch: &mut BitWriter,
    payload: &LcrGlobalPayload,
    dependent_xlayers_flag: bool,
    global_atlas_id_present: bool,
) -> WriteResult<()> {
    scratch.write_leb128(payload.data_size)?;

    let content_start = scratch.bit_len();

    let map_present = dependent_xlayers_flag && payload.xlayer_id > 0;
    match (map_present, payload.num_dependent_xlayer_map) {
        (true, Some(map)) => scratch.write_bits(map, u32::from(payload.xlayer_id))?,
        (false, None) => {}
        _ => return Err(non_canonical("num_dependent_gate")),
    }

    let ctx = XlayerCtx {
        is_global: true,
        global_atlas_id_present,
        local_atlas_id_present: false,
    };
    write_lcr_xlayer_info(scratch, &payload.xlayer_info, &ctx)?;

    let content_bits = scratch.bit_len() - content_start;
    let total_bits = u64::from(payload.data_size) * 8;
    let expected_remaining = total_bits
        .checked_sub(content_bits)
        .ok_or_else(|| non_canonical("payload_size"))?;
    if expected_remaining != payload.remaining_payload_bits {
        return Err(non_canonical("payload_size"));
    }
    scratch.write_zero_bits(expected_remaining);
    Ok(())
}

fn write_lcr_xlayer_info(
    scratch: &mut BitWriter,
    info: &LcrXlayerInfo,
    ctx: &XlayerCtx,
) -> WriteResult<()> {
    scratch.write_flag(info.rep_info.is_some())?;
    scratch.write_flag(info.purpose_id.is_some())?;
    scratch.write_flag(info.color_info.is_some())?;
    scratch.write_flag(info.embedded_layer_info.is_some())?;

    if let Some(rep) = &info.rep_info {
        write_lcr_rep_info(scratch, rep)?;
    }
    if let Some(purpose) = info.purpose_id {
        scratch.write_bits_u8(purpose, 7)?;
    }
    if let Some(color) = &info.color_info {
        write_lcr_xlayer_color_info(scratch, color)?;
    }

    scratch.align_to_byte();

    if let Some(embedded) = &info.embedded_layer_info {
        if info.xlayer_atlas.is_some() {
            return Err(non_canonical("embedded_atlas_exclusive"));
        }
        write_lcr_embedded_layer_info(scratch, embedded, ctx.atlas_segment_present())
    } else if ctx.is_global && ctx.global_atlas_id_present {
        let atlas = info
            .xlayer_atlas
            .as_ref()
            .ok_or_else(|| non_canonical("xlayer_atlas_gate"))?;
        scratch.write_bits_u8(atlas.atlas_segment_id, 8)?;
        scratch.write_bits_u8(atlas.priority_order, 8)?;
        scratch.write_bits_u8(atlas.rendering_method, 8)
    } else {
        if info.xlayer_atlas.is_some() {
            return Err(non_canonical("embedded_atlas_exclusive"));
        }
        Ok(())
    }
}

fn write_lcr_rep_info(scratch: &mut BitWriter, rep: &LcrRepInfo) -> WriteResult<()> {
    scratch.write_uvlc(rep.max_pic_width)?;
    scratch.write_uvlc(rep.max_pic_height)?;
    scratch.write_flag(rep.format_info.is_some())?;
    scratch.write_flag(rep.cropping_window.is_some())?;

    if let Some(format) = rep.format_info {
        scratch.write_uvlc(format.bit_depth_idc)?;
        scratch.write_uvlc(format.chroma_format_idc)?;
    }
    if let Some(window) = rep.cropping_window {
        scratch.write_uvlc(window.left)?;
        scratch.write_uvlc(window.right)?;
        scratch.write_uvlc(window.top)?;
        scratch.write_uvlc(window.bottom)?;
    }
    Ok(())
}

fn write_lcr_xlayer_color_info(
    scratch: &mut BitWriter,
    color: &LcrXlayerColorInfo,
) -> WriteResult<()> {
    scratch.write_rg(color.color_description_idc, 2)?;
    match (color.color_description_idc == 0, color.primaries) {
        (true, Some((primaries, transfer, matrix))) => {
            scratch.write_bits_u8(primaries, 8)?;
            scratch.write_bits_u8(transfer, 8)?;
            scratch.write_bits_u8(matrix, 8)?;
        }
        (false, None) => {}
        _ => return Err(non_canonical("color_primaries_gate")),
    }
    scratch.write_flag(color.full_range_flag)
}

fn write_lcr_embedded_layer_info(
    scratch: &mut BitWriter,
    embedded: &LcrEmbeddedLayerInfo,
    atlas_segment_present: bool,
) -> WriteResult<()> {
    scratch.write_bits_u8(embedded.mlayer_map, 8)?;

    let set_bits = (0u8..8).filter(|&j| embedded.mlayer_map & (1u8 << j) != 0);
    if embedded.layers.len() != set_bits.clone().count() {
        return Err(non_canonical("mlayer_layer_count"));
    }

    for (layer, j) in embedded.layers.iter().zip(set_bits) {
        if layer.mlayer_index != j {
            return Err(non_canonical("mlayer_index"));
        }

        scratch.write_bits_u8(layer.tlayer_map, MAX_NUM_TLAYERS)?;

        match (
            atlas_segment_present,
            layer.atlas_segment_id,
            layer.priority_order,
            layer.rendering_method,
        ) {
            (true, Some(seg), Some(prio), Some(method)) => {
                scratch.write_bits_u8(seg, 8)?;
                scratch.write_bits_u8(prio, 8)?;
                scratch.write_bits_u8(method, 8)?;
            }
            (false, None, None, None) => {}
            _ => return Err(non_canonical("embedded_atlas_gate")),
        }

        scratch.write_bits_u8(layer.layer_type, 8)?;
        match (layer.layer_type == AUX_LAYER, layer.auxiliary_type) {
            (true, Some(aux)) => scratch.write_bits_u8(aux, 8)?,
            (false, None) => {}
            _ => return Err(non_canonical("aux_type_gate")),
        }

        scratch.write_bits_u8(layer.view_type, 8)?;
        match (layer.view_type == VIEW_EXPLICIT, layer.view_id) {
            (true, Some(view)) => scratch.write_bits_u8(view, 8)?,
            (false, None) => {}
            _ => return Err(non_canonical("view_id_gate")),
        }

        match (j > 0, layer.dependent_layer_map) {
            (true, Some(map)) => scratch.write_bits(map, u32::from(j))?,
            (false, None) => {}
            _ => return Err(non_canonical("dependent_layer_map_gate")),
        }

        scratch.write_flag(layer.same_sh_max_resolution_flag)?;
        match (
            layer.same_sh_max_resolution_flag,
            layer.max_expected_width,
            layer.max_expected_height,
        ) {
            (false, Some(width), Some(height)) => {
                scratch.write_uvlc(width)?;
                scratch.write_uvlc(height)?;
            }
            (true, None, None) => {}
            _ => return Err(non_canonical("max_expected_gate")),
        }

        scratch.align_to_byte();
    }

    Ok(())
}

fn derive_xlayer_ids(xlayer_map: u32) -> impl Iterator<Item = u8> + Clone {
    (0u8..31).filter(move |&i| xlayer_map & (1u32 << u32::from(i)) != 0)
}

fn non_canonical(what: &'static str) -> WriteError {
    WriteError::NonCanonicalLayerConfigRecord { what }
}

#[cfg(test)]
include!("layer_config_record_tests.rs");
