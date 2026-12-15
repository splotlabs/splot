// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Metadata OBU syntax (`OBU_METADATA_SHORT` / `OBU_METADATA_GROUP`) and locally decidable § 6.16 checks.

use splot_core::annexb::ObuEnvelope;
use splot_core::error::Error;
use splot_core::headers::metadata::{
    MetadataGroupObu, MetadataPayload, MetadataShortObu, MetadataType, MetadataUnit,
};

use super::{emit_syntax_or_parse_error, emit_tail_error};
use crate::diagnostic::{ValidationReport, check_err, check_warn, emit_err, emit_warn};

pub(super) fn check_metadata_short(
    obu: &ObuEnvelope<'_>,
    res: &Result<(Box<MetadataShortObu>, Result<(), Error>), Error>,
    rep: &mut ValidationReport,
) {
    let off = obu.offset;
    match res {
        Ok((m, tail)) => {
            check_err!(m.muh_layer_idc >= 3 => rep, off, "metadata/short-layer-idc-out-of-range", "6.16.2"; "muh_layer_idc {} must be less than 3 for OBU_METADATA_SHORT", m.muh_layer_idc);
            check_warn!(!m.muh_cancel_flag && m.muh_persistence_idc >= 4 => rep, off, "metadata/persistence-idc-reserved", "6.16.3"; "muh_persistence_idc {} is reserved for AOMedia use; not defined by this version of the specification", m.muh_persistence_idc);
            if let Some(u) = &m.unit {
                check_metadata_unit_payload(u, obu, rep);
            }
            emit_tail_error(tail, rep);
        }
        Err(e) => emit_syntax_or_parse_error(e, "5.17.2", rep),
    }
}

pub(super) fn check_metadata_group(
    obu: &ObuEnvelope<'_>,
    res: &Result<(Box<MetadataGroupObu>, Result<(), Error>), Error>,
    rep: &mut ValidationReport,
) {
    let (off, obu_m) = (obu.offset, obu.header.embedded_layer_id.get());
    match res {
        Ok((group, tail)) => {
            for u in &group.units {
                check_warn!(u.muh_reserved_zero_2bits.is_some_and(|r| r != 0) => rep, off, "metadata/group-reserved-bits-nonzero", "6.16.3"; "muh_reserved_zero_2bits must be 0 (found {}); the value is ignored by a decoder", u.muh_reserved_zero_2bits.unwrap_or(0));
                check_warn!(u.muh_layer_idc.is_some_and(|l| l >= 4) => rep, off, "metadata/group-layer-idc-reserved", "6.16.3"; "muh_layer_idc {} is reserved for AOMedia use; not defined by this version of the specification", u.muh_layer_idc.unwrap_or(0));
                check_warn!(u.muh_persistence_idc.is_some_and(|p| p >= 4) => rep, off, "metadata/persistence-idc-reserved", "6.16.3"; "muh_persistence_idc {} is reserved for AOMedia use; not defined by this version of the specification", u.muh_persistence_idc.unwrap_or(0));
                check_err!(u.muh_xlayer_map.is_some_and(|xm| (xm & (1 << 31)) != 0) => rep, off, "metadata/group-xlayer-map-global-bit-set", "6.16.3"; "bit 31 of muh_xlayer_map must be 0");
                check_err!(obu_m > 0 && u.muh_mlayer_maps.iter().any(|&m| u16::from(m) & ((1u16 << obu_m) - 1) != 0) => rep, off, "metadata/group-mlayer-map-below-obu-mlayer", "6.16.3"; "muh_mlayer_map must not set a bit below obu_mlayer_id ({obu_m})");
                check_err!(u.metadata_type == MetadataType::TemporalPointInfo => rep, off, "metadata/temporal-point-info-not-short", "6.16.11"; "METADATA_TYPE_TEMPORAL_POINT_INFO must only appear in an OBU_METADATA_SHORT");
                if let Some(mu) = &u.unit {
                    check_metadata_unit_payload(mu, obu, rep);
                }
            }
            emit_tail_error(tail, rep);
        }
        Err(e) => emit_syntax_or_parse_error(e, "5.17.3", rep),
    }
}

fn check_metadata_unit_payload(
    unit: &MetadataUnit,
    obu: &ObuEnvelope<'_>,
    rep: &mut ValidationReport,
) {
    let off = obu.offset;
    match &unit.payload {
        MetadataPayload::Timecode(tc) => {
            check_warn!(tc.counting_type >= 7 => rep, off, "metadata/timecode-counting-type-reserved", "6.16.7"; "counting_type {} is reserved for AOMedia use; not defined by this version of the specification", tc.counting_type);
            check_err!(tc.seconds_value.is_some_and(|v| v > 59) => rep, off, "metadata/timecode-seconds-out-of-range", "6.16.7"; "seconds_value {} must be in the range 0 to 59", tc.seconds_value.unwrap_or(0));
            check_err!(tc.minutes_value.is_some_and(|v| v > 59) => rep, off, "metadata/timecode-minutes-out-of-range", "6.16.7"; "minutes_value {} must be in the range 0 to 59", tc.minutes_value.unwrap_or(0));
            check_err!(tc.hours_value.is_some_and(|v| v > 23) => rep, off, "metadata/timecode-hours-out-of-range", "6.16.7"; "hours_value {} must be in the range 0 to 23", tc.hours_value.unwrap_or(0));
        }
        MetadataPayload::ScanType(st) if st.mps_pic_struct_type > 12 => {
            emit_err!(rep, off, "metadata/scan-type-pic-struct-reserved", "6.16.10"; "mps_pic_struct_type {} is reserved (must be 12 or less)", st.mps_pic_struct_type);
        }
        MetadataPayload::DecodedFrameHash(fh) if fh.reserved != 0 => {
            emit_warn!(rep, off, "metadata/decoded-frame-hash-reserved-nonzero", "6.16.13"; "reserved must be 0 (found {}); the value is ignored by a decoder", fh.reserved);
        }
        _ => {}
    }
}
