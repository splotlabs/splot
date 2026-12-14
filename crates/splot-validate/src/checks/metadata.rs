// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Metadata OBU syntax (`OBU_METADATA_SHORT` / `OBU_METADATA_GROUP`) and the locally decidable § 6.16 per-unit conformance diagnostics (AV2 § 5.17 / § 6.16).

use splot_core::annexb::ObuEnvelope;
use splot_core::error::Error;
use splot_core::headers::metadata::{
    MetadataGroupObu, MetadataGroupUnit, MetadataPayload, MetadataShortObu, MetadataType,
    MetadataUnit,
};

use super::{emit_syntax_or_parse_error, emit_tail_error};
use crate::diagnostic::{ValidationReport, emit_err, emit_warn};

pub(super) fn check_metadata_short(
    obu: &ObuEnvelope<'_>,
    result: &Result<(Box<MetadataShortObu>, Result<(), Error>), Error>,
    report: &mut ValidationReport,
) {
    let off = obu.offset;
    match result {
        Ok((m, tail)) => {
            if m.muh_layer_idc >= 3 {
                emit_err!(report, off, "metadata/short-layer-idc-out-of-range", "6.16.2"; "muh_layer_idc {} must be less than 3 for OBU_METADATA_SHORT", m.muh_layer_idc);
            }
            if !m.muh_cancel_flag && m.muh_persistence_idc >= 4 {
                emit_warn!(report, off, "metadata/persistence-idc-reserved", "6.16.3"; "muh_persistence_idc {} is reserved for AOMedia use; not defined by this version of the specification", m.muh_persistence_idc);
            }
            if let Some(unit) = &m.unit {
                check_metadata_unit_payload(unit, obu, report);
            }
            emit_tail_error(tail, report);
        }
        Err(error) => emit_syntax_or_parse_error(error, "5.17.2", report),
    }
}

pub(super) fn check_metadata_group(
    obu: &ObuEnvelope<'_>,
    result: &Result<(Box<MetadataGroupObu>, Result<(), Error>), Error>,
    report: &mut ValidationReport,
) {
    match result {
        Ok((group, tail)) => {
            for unit in &group.units {
                check_metadata_group_unit(unit, obu, report);
            }
            emit_tail_error(tail, report);
        }
        Err(error) => emit_syntax_or_parse_error(error, "5.17.3", report),
    }
}

fn check_metadata_group_unit(
    unit: &MetadataGroupUnit,
    obu: &ObuEnvelope<'_>,
    report: &mut ValidationReport,
) {
    let off = obu.offset;
    if let Some(reserved) = unit.muh_reserved_zero_2bits
        && reserved != 0
    {
        emit_warn!(report, off, "metadata/group-reserved-bits-nonzero", "6.16.3"; "muh_reserved_zero_2bits must be 0 (found {reserved}); the value is ignored by a decoder");
    }
    if let Some(layer_idc) = unit.muh_layer_idc
        && layer_idc >= 4
    {
        emit_warn!(report, off, "metadata/group-layer-idc-reserved", "6.16.3"; "muh_layer_idc {layer_idc} is reserved for AOMedia use; not defined by this version of the specification");
    }
    if let Some(persistence_idc) = unit.muh_persistence_idc
        && persistence_idc >= 4
    {
        emit_warn!(report, off, "metadata/persistence-idc-reserved", "6.16.3"; "muh_persistence_idc {persistence_idc} is reserved for AOMedia use; not defined by this version of the specification");
    }
    if let Some(xlayer_map) = unit.muh_xlayer_map
        && (xlayer_map & (1 << 31)) != 0
    {
        emit_err!(report, off, "metadata/group-xlayer-map-global-bit-set", "6.16.3"; "bit 31 of muh_xlayer_map must be 0");
    }
    let obu_mlayer_id = obu.header.embedded_layer_id.get();
    if obu_mlayer_id > 0 {
        let mask = (1u16 << obu_mlayer_id) - 1;
        if unit
            .muh_mlayer_maps
            .iter()
            .any(|&m| u16::from(m) & mask != 0)
        {
            emit_err!(report, off, "metadata/group-mlayer-map-below-obu-mlayer", "6.16.3"; "muh_mlayer_map must not set a bit below obu_mlayer_id ({obu_mlayer_id})");
        }
    }
    if unit.metadata_type == MetadataType::TemporalPointInfo {
        emit_err!(report, off, "metadata/temporal-point-info-not-short", "6.16.11"; "METADATA_TYPE_TEMPORAL_POINT_INFO must only appear in an OBU_METADATA_SHORT");
    }
    if let Some(metadata_unit) = &unit.unit {
        check_metadata_unit_payload(metadata_unit, obu, report);
    }
}

fn check_metadata_unit_payload(
    unit: &MetadataUnit,
    obu: &ObuEnvelope<'_>,
    report: &mut ValidationReport,
) {
    let off = obu.offset;
    match &unit.payload {
        MetadataPayload::Timecode(tc) => {
            if tc.counting_type >= 7 {
                emit_warn!(report, off, "metadata/timecode-counting-type-reserved", "6.16.7"; "counting_type {} is reserved for AOMedia use; not defined by this version of the specification", tc.counting_type);
            }
            for (rule, field, value, max) in [
                (
                    "metadata/timecode-seconds-out-of-range",
                    "seconds_value",
                    tc.seconds_value,
                    59,
                ),
                (
                    "metadata/timecode-minutes-out-of-range",
                    "minutes_value",
                    tc.minutes_value,
                    59,
                ),
                (
                    "metadata/timecode-hours-out-of-range",
                    "hours_value",
                    tc.hours_value,
                    23,
                ),
            ] {
                if let Some(v) = value
                    && v > max
                {
                    emit_err!(report, off, rule, "6.16.7"; "{field} {v} must be in the range 0 to {max}");
                }
            }
        }
        MetadataPayload::ScanType(st) if st.mps_pic_struct_type > 12 => {
            emit_err!(report, off, "metadata/scan-type-pic-struct-reserved", "6.16.10"; "mps_pic_struct_type {} is reserved (must be 12 or less)", st.mps_pic_struct_type);
        }
        MetadataPayload::DecodedFrameHash(fh) if fh.reserved != 0 => {
            emit_warn!(report, off, "metadata/decoded-frame-hash-reserved-nonzero", "6.16.13"; "reserved must be 0 (found {}); the value is ignored by a decoder", fh.reserved);
        }
        _ => {}
    }
}
