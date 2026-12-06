// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The `operating_point_set_obu()` writer (AV2 v1.0.0 § 5.10, § 5.11,
//! § 5.11.1-§ 5.11.5, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-10`) — the
//! inverse of [`crate::headers::operating_point_set::parse_operating_point_set`].

use crate::headers::operating_point_set::{
    OperatingPointPayload, OperatingPointSet, OpsColorInfo, OpsDecoderModelInfo, OpsMlayerInfo,
    OpsMlayerSource, OpsXlayerEntry,
};
use crate::types::ExtendedLayerId;
use crate::write::bit_writer::BitWriter;
use crate::write::error::{WriteError, WriteResult};

const OPS_ID_BITS: u32 = 4;
const OPS_COUNT_BITS: u32 = 3;
const OPS_PRIORITY_BITS: u32 = 4;
const OPS_INTENT_BITS: u32 = 7;
const OPS_RESERVED_2BITS: u32 = 2;
const OPS_XLAYER_MAP_BITS: u32 = 31;
const OPS_MLAYER_MAP_BITS: u32 = 8;
const OPS_TLAYER_MAP_BITS: u32 = 4;
const OPS_EMBEDDED_OPS_ID_BITS: u32 = 4;
const OPS_EMBEDDED_OP_INDEX_BITS: u32 = 3;
const OPS_INITIAL_DISPLAY_DELAY_BITS: u32 = 4;
const OPS_COLOR_DESCRIPTION_RG: u32 = 2;
const OPS_COLOR_F8: u32 = 8;
const OPS_XLAYER_MAP_LAYERS: u8 = 31;
const OPS_MLAYER_MAP_LAYERS: u8 = 8;

/// Writes an `operating_point_set_obu()` body (AV2 v1.0.0 § 5.10, § 5.11), the
/// inverse of [`crate::headers::operating_point_set::parse_operating_point_set`].
/// `obu_xlayer_id` is the OBU's `obu_xlayer_id` (it selects the global vs local
/// branches and must equal `ops.xlayer_id`). The OBU header and the extensible OBU
/// tail are the dispatch's job ([`crate::write::write_complete_obu`]); this writes
/// the typed body only.
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_operating_point_set(
    writer: &mut BitWriter,
    ops: &OperatingPointSet,
    obu_xlayer_id: ExtendedLayerId,
) -> WriteResult<()> {
    writer.draft_aligned(|scratch| {
        if ops.xlayer_id != obu_xlayer_id {
            return Err(non_canonical("xlayer_id"));
        }
        let is_global = obu_xlayer_id.is_global();

        scratch.write_flag(ops.reset_flag)?;
        scratch.write_bits_u8(ops.ops_id, OPS_ID_BITS)?;
        scratch.write_bits_u8(ops.ops_cnt, OPS_COUNT_BITS)?;

        if ops.ops_cnt == 0 {
            reject_reset_invariants(ops)?;
        } else {
            let priority = ops
                .priority
                .ok_or_else(|| non_canonical("reset_branch_field"))?;
            let intent = ops
                .intent
                .ok_or_else(|| non_canonical("reset_branch_field"))?;
            scratch.write_bits_u8(priority, OPS_PRIORITY_BITS)?;
            scratch.write_bits_u8(intent, OPS_INTENT_BITS)?;
            scratch.write_flag(ops.intent_present)?;
            scratch.write_flag(ops.ptl_present)?;
            scratch.write_flag(ops.color_info_present)?;
            if is_global {
                let idc = ops
                    .mlayer_info_idc
                    .ok_or_else(|| non_canonical("mlayer_info_idc_scope"))?;
                if ops.local_reserved_2bits.is_some() {
                    return Err(non_canonical("local_reserved_scope"));
                }
                scratch.write_bits_u8(idc, OPS_RESERVED_2BITS)?;
            } else {
                let reserved = ops
                    .local_reserved_2bits
                    .ok_or_else(|| non_canonical("local_reserved_scope"))?;
                if ops.mlayer_info_idc.is_some() {
                    return Err(non_canonical("mlayer_info_idc_scope"));
                }
                scratch.write_bits_u8(reserved, OPS_RESERVED_2BITS)?;
            }

            if ops.payloads.len() != usize::from(ops.ops_cnt) {
                return Err(non_canonical("payload_count"));
            }
            for (index, payload) in ops.payloads.iter().enumerate() {
                if usize::from(payload.index) != index {
                    return Err(non_canonical("payload_index"));
                }
                write_operating_point_payload(scratch, ops, obu_xlayer_id, payload)?;
            }
        }
        Ok(())
    })
}

fn reject_reset_invariants(ops: &OperatingPointSet) -> WriteResult<()> {
    if ops.priority.is_some() || ops.intent.is_some() {
        return Err(non_canonical("reset_branch_field"));
    }
    if ops.intent_present {
        return Err(non_canonical("intent_present_reset"));
    }
    if ops.ptl_present {
        return Err(non_canonical("ptl_present_reset"));
    }
    if ops.color_info_present {
        return Err(non_canonical("color_present_reset"));
    }
    if ops.mlayer_info_idc.is_some() {
        return Err(non_canonical("mlayer_info_idc_scope"));
    }
    if ops.local_reserved_2bits.is_some() {
        return Err(non_canonical("local_reserved_scope"));
    }
    if !ops.payloads.is_empty() {
        return Err(non_canonical("payload_count"));
    }
    Ok(())
}

fn write_operating_point_payload(
    scratch: &mut BitWriter,
    ops: &OperatingPointSet,
    obu_xlayer_id: ExtendedLayerId,
    payload: &OperatingPointPayload,
) -> WriteResult<()> {
    let mut body = BitWriter::new();

    if ops.intent_present {
        let op_intent = payload
            .op_intent
            .ok_or_else(|| non_canonical("op_intent_gate"))?;
        body.write_bits_u8(op_intent, OPS_INTENT_BITS)?;
    } else if payload.op_intent.is_some() {
        return Err(non_canonical("op_intent_gate"));
    }

    write_top_level_ptl(&mut body, ops, obu_xlayer_id, payload)?;

    if ops.color_info_present {
        let color = payload
            .color_info
            .as_ref()
            .ok_or_else(|| non_canonical("color_info_gate"))?;
        write_ops_color_info(&mut body, color)?;
    } else if payload.color_info.is_some() {
        return Err(non_canonical("color_info_gate"));
    }

    body.write_flag(payload.decoder_model_info.is_some())?;
    if let Some(dm) = &payload.decoder_model_info {
        write_ops_decoder_model_info(&mut body, dm)?;
    }

    body.write_flag(payload.initial_display_delay_minus_1.is_some())?;
    if let Some(delay) = payload.initial_display_delay_minus_1 {
        body.write_bits_u8(delay, OPS_INITIAL_DISPLAY_DELAY_BITS)?;
    }

    write_xlayer_section(&mut body, ops, obu_xlayer_id, payload)?;

    body.align_to_byte();
    let ops_bytes =
        u32::try_from(body.bit_len() / 8).map_err(|_| non_canonical("ops_data_size"))?;
    if payload.computed_size_bytes != ops_bytes {
        return Err(non_canonical("ops_computed_size"));
    }

    scratch.write_leb128(payload.declared_size_bytes)?;
    scratch.append(&body)
}

fn write_top_level_ptl(
    body: &mut BitWriter,
    ops: &OperatingPointSet,
    obu_xlayer_id: ExtendedLayerId,
    payload: &OperatingPointPayload,
) -> WriteResult<()> {
    if obu_xlayer_id.is_global() {
        if ops.ptl_present {
            let aggregate = payload
                .aggregate_info
                .as_ref()
                .ok_or_else(|| non_canonical("aggregate_info_gate"))?;
            crate::write::write_aggregate_info_fields(
                body,
                aggregate.config_idc,
                aggregate.aggregate_level_idx,
                aggregate.max_tier_flag,
                aggregate.max_interop,
            )?;
        } else if payload.aggregate_info.is_some() {
            return Err(non_canonical("aggregate_info_gate"));
        }
    } else {
        if payload.aggregate_info.is_some() {
            return Err(non_canonical("aggregate_info_gate"));
        }
        if payload.xlayer_map.is_some() {
            return Err(non_canonical("xlayer_map_scope"));
        }
        if payload.xlayer_entries.len() != 1 {
            return Err(non_canonical("xlayer_entries"));
        }
        let entry = &payload.xlayer_entries[0];
        if entry.xlayer_id != obu_xlayer_id {
            return Err(non_canonical("xlayer_entries"));
        }
        write_entry_ptl(body, ops, entry, obu_xlayer_id)?;
    }
    Ok(())
}

fn write_xlayer_section(
    body: &mut BitWriter,
    ops: &OperatingPointSet,
    obu_xlayer_id: ExtendedLayerId,
    payload: &OperatingPointPayload,
) -> WriteResult<()> {
    if obu_xlayer_id.is_global() {
        let map = payload
            .xlayer_map
            .ok_or_else(|| non_canonical("xlayer_map_scope"))?;
        let expected = (0..OPS_XLAYER_MAP_LAYERS).filter(|j| map & (1u32 << u32::from(*j)) != 0);
        if payload.xlayer_entries.len() != expected.clone().count() {
            return Err(non_canonical("xlayer_entries"));
        }
        body.write_bits(map, OPS_XLAYER_MAP_BITS)?;
        for (entry, layer_bit) in payload.xlayer_entries.iter().zip(expected) {
            let entry_xlayer = ExtendedLayerId::from_bits(layer_bit);
            if entry.xlayer_id != entry_xlayer {
                return Err(non_canonical("xlayer_entries"));
            }
            write_global_entry(body, ops, entry, entry_xlayer)?;
        }
    } else {
        let entry = &payload.xlayer_entries[0];
        match &entry.mlayer {
            OpsMlayerSource::Explicit(mlayer) => write_ops_mlayer_info(body, mlayer)?,
            _ => return Err(non_canonical("local_entry_mlayer")),
        }
    }
    Ok(())
}

fn write_global_entry(
    body: &mut BitWriter,
    ops: &OperatingPointSet,
    entry: &OpsXlayerEntry,
    entry_xlayer: ExtendedLayerId,
) -> WriteResult<()> {
    write_entry_ptl(body, ops, entry, entry_xlayer)?;
    write_global_mlayer_source(body, ops.mlayer_info_idc, &entry.mlayer)
}

fn write_entry_ptl(
    body: &mut BitWriter,
    ops: &OperatingPointSet,
    entry: &OpsXlayerEntry,
    target_xlayer: ExtendedLayerId,
) -> WriteResult<()> {
    if ops.ptl_present {
        let ptl = entry
            .ptl_info
            .as_ref()
            .ok_or_else(|| non_canonical("entry_ptl_gate"))?;
        if ptl.target_xlayer_id != target_xlayer {
            return Err(non_canonical("entry_ptl_gate"));
        }
        crate::write::write_seq_ptl_fields(
            body,
            ptl.seq_profile_idc.get(),
            ptl.level_idx,
            ptl.tier_flag,
            ptl.mlayer_count,
            ptl.reserved_2bits,
        )?;
    } else if entry.ptl_info.is_some() {
        return Err(non_canonical("entry_ptl_gate"));
    }
    Ok(())
}

fn write_global_mlayer_source(
    body: &mut BitWriter,
    mlayer_info_idc: Option<u8>,
    source: &OpsMlayerSource,
) -> WriteResult<()> {
    match mlayer_info_idc {
        Some(1) => match source {
            OpsMlayerSource::Explicit(mlayer) => write_ops_mlayer_info(body, mlayer),
            _ => Err(non_canonical("global_mlayer_source")),
        },
        Some(2) => match source {
            OpsMlayerSource::Explicit(mlayer) => {
                body.write_bit(1)?;
                write_ops_mlayer_info(body, mlayer)
            }
            OpsMlayerSource::Inherited {
                embedded_ops_id,
                embedded_op_index,
            } => {
                body.write_bit(0)?;
                body.write_bits_u8(*embedded_ops_id, OPS_EMBEDDED_OPS_ID_BITS)?;
                body.write_bits_u8(*embedded_op_index, OPS_EMBEDDED_OP_INDEX_BITS)
            }
            OpsMlayerSource::Absent => Err(non_canonical("global_mlayer_source")),
        },
        _ => match source {
            OpsMlayerSource::Absent => Ok(()),
            _ => Err(non_canonical("global_mlayer_source")),
        },
    }
}

fn write_ops_decoder_model_info(body: &mut BitWriter, dm: &OpsDecoderModelInfo) -> WriteResult<()> {
    body.write_uvlc(dm.decoder_buffer_delay)?;
    body.write_uvlc(dm.encoder_buffer_delay)?;
    body.write_flag(dm.low_delay_mode_flag)
}

fn write_ops_color_info(body: &mut BitWriter, color: &OpsColorInfo) -> WriteResult<()> {
    body.write_rg(color.color_description_idc, OPS_COLOR_DESCRIPTION_RG)?;
    if color.color_description_idc == 0 {
        let primaries = color
            .color_primaries
            .ok_or_else(|| non_canonical("color_triple_gate"))?;
        let transfer = color
            .transfer_characteristics
            .ok_or_else(|| non_canonical("color_triple_gate"))?;
        let matrix = color
            .matrix_coefficients
            .ok_or_else(|| non_canonical("color_triple_gate"))?;
        body.write_bits_u8(primaries, OPS_COLOR_F8)?;
        body.write_bits_u8(transfer, OPS_COLOR_F8)?;
        body.write_bits_u8(matrix, OPS_COLOR_F8)?;
    } else if color.color_primaries.is_some()
        || color.transfer_characteristics.is_some()
        || color.matrix_coefficients.is_some()
    {
        return Err(non_canonical("color_triple_gate"));
    }
    body.write_flag(color.full_range_flag)
}

fn write_ops_mlayer_info(body: &mut BitWriter, mlayer: &OpsMlayerInfo) -> WriteResult<()> {
    let expected = (0..OPS_MLAYER_MAP_LAYERS).filter(|j| mlayer.mlayer_map & (1u8 << j) != 0);
    if mlayer.tlayer_maps.len() != expected.clone().count() {
        return Err(non_canonical("mlayer_tlayer_maps"));
    }
    body.write_bits_u8(mlayer.mlayer_map, OPS_MLAYER_MAP_BITS)?;
    for (&(layer, tlayer_map), expected_layer) in mlayer.tlayer_maps.iter().zip(expected) {
        if layer != expected_layer {
            return Err(non_canonical("mlayer_tlayer_maps"));
        }
        body.write_bits_u8(tlayer_map, OPS_TLAYER_MAP_BITS)?;
    }
    Ok(())
}

fn non_canonical(what: &'static str) -> WriteError {
    WriteError::NonCanonicalOperatingPointSet { what }
}

#[cfg(test)]
include!("operating_point_set_tests.rs");
