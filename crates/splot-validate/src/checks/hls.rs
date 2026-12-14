// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Stateless high-level-syntax OBU checks: MSDO, multi-frame header, layer configuration record, and content interpretation (AV2 § 5.6 – § 5.15).

use splot_core::annexb::ObuEnvelope;
use splot_core::error::Error;
use splot_core::headers::content_interpretation::ContentInterpretation;
use splot_core::headers::layer_config_record::LayerConfigurationRecord;
use splot_core::hls::{MultiFrameHeader, MultistreamDecoderOperation};
use splot_core::hls_state::lcr::{LcrViolation, validate_lcr_record};
use splot_core::level::{is_defined_config_idc, is_defined_max_interop, is_reserved_level};

use super::{emit_syntax_or_parse_error, emit_tail_error, payload_parse_error_diagnostic};
use crate::diagnostic::{ValidationReport, emit_err, emit_warn};

pub(super) fn check_msdo(
    obu: &ObuEnvelope<'_>,
    result: &Result<(MultistreamDecoderOperation, Result<(), Error>), Error>,
    report: &mut ValidationReport,
) {
    let (h, off) = (&obu.header, obu.offset);
    let (t, m, x) = (
        h.temporal_layer_id.get(),
        h.embedded_layer_id.get(),
        h.extended_layer_id.get(),
    );
    if t != 0 || m != 0 || !h.extended_layer_id.is_global() {
        emit_err!(report, off, "msdo/non-global-layer-id", "6.6"; "OBU_MSDO requires obu_tlayer_id == 0, obu_mlayer_id == 0, and obu_xlayer_id == GLOBAL_XLAYER_ID (found tlayer={t}, mlayer={m}, xlayer={x})");
    }
    match result {
        Ok((msdo, tail)) => {
            if msdo.num_streams_minus_2 > 2 {
                emit_err!(report, off, "msdo/too-many-streams", "6.6"; "num_streams_minus_2 {} must not exceed 2", msdo.num_streams_minus_2);
            }
            let mp = msdo.multistream_profile_idc.get();
            for (i, sub) in msdo.sub_streams().iter().enumerate() {
                if mp < sub.sub_stream_max_profile {
                    emit_err!(report, off, "msdo/profile-below-substream-max", "6.6"; "multistream_profile_idc {mp} is below sub_stream_max_profile[{i}] {} (§ 6.6: multistream_profile_idc must be >= every sub_stream_max_profile[i])", sub.sub_stream_max_profile);
                }
            }
            if is_reserved_level(msdo.multistream_level_idx) {
                emit_err!(report, off, "annex-a/level-reserved", "A.4"; "multistream_level_idx {} is reserved by Table A.7.", msdo.multistream_level_idx);
            }
            if msdo.multistream_profile_idc.is_reserved() {
                emit_err!(report, off, "annex-a/profile-reserved", "A.2"; "multistream_profile_idc {mp} is reserved (5..=30); it conforms to no AV2 profile defined in this version of the specification (§ 6.6 binds its value space to seq_profile_idc / Annex A.2 Table A.1; the spec's \"Table A.4\" cross-reference is an erratum)");
            }
            emit_tail_error(tail, report);
        }
        Err(error) => report.push(payload_parse_error_diagnostic(error, "5.6")),
    }
}

pub(super) fn check_multi_frame_header(
    obu: &ObuEnvelope<'_>,
    result: &Result<(Box<MultiFrameHeader>, Result<(), Error>), Error>,
    report: &mut ValidationReport,
) {
    let off = obu.offset;
    match result {
        Ok((mfh, tail)) => {
            if !mfh.seq_header_id_in_range() {
                emit_err!(report, off, "mfh/seq-header-id-out-of-range", "6.4.1"; "mfh_seq_header_id {} must be less than MAX_SEQ_NUM (16)", mfh.mfh_seq_header_id);
            }
            if !mfh.mfh_id_in_range() {
                emit_err!(report, off, "mfh/id-out-of-range", "5.7"; "mfhId {} must be less than MAX_MFH_NUM (16)", mfh.mfh_id());
            }
            emit_tail_error(tail, report);
        }
        Err(error) => report.push(payload_parse_error_diagnostic(error, "5.7")),
    }
}

pub(super) fn check_layer_config_record(
    obu: &ObuEnvelope<'_>,
    result: &Result<(Box<LayerConfigurationRecord>, Result<(), Error>), Error>,
    report: &mut ValidationReport,
) {
    let off = obu.offset;
    match result {
        Ok((record, tail)) => {
            if record.has_nonzero_reserved_bits() {
                emit_warn!(report, off, "lcr/reserved-bits-nonzero", "6.8"; "a layer configuration record reserved-zero field is non-zero; the value is ignored by a decoder");
            }
            validate_lcr_record(record, |violation| match violation {
                LcrViolation::GlobalIdOutOfRange(_) => {
                    emit_err!(report, off, "lcr/global-id-out-of-range", "6.8.2"; "lcr_global_config_record_id must be in the range 1 to 7 (found 0)");
                }
                LcrViolation::GlobalXLayerMapInvalid(0) => {
                    emit_err!(report, off, "lcr/xlayer-map-empty", "6.8.2"; "lcr_xlayer_map must be in the range 1 to (1 << 31) - 1 (found 0)");
                }
                LcrViolation::GlobalXLayerMapInvalid(_) => {}
                LcrViolation::LocalIdZero => {
                    emit_err!(report, off, "lcr/local-id-zero", "6.8.3"; "lcr_local_id must not be equal to 0");
                }
            });
            if let LayerConfigurationRecord::Global(global) = record.as_ref() {
                if global.dependent_xlayers_flag {
                    emit_warn!(report, off, "lcr/dependent-xlayers-flag-nonzero", "6.8.2"; "lcr_dependent_xlayers_flag must be 0; the value is ignored by a decoder");
                }
                if let Some(agg) = global.aggregate_info.as_ref() {
                    if !is_defined_config_idc(agg.config_idc) {
                        emit_err!(report, off, "lcr/config-idc-reserved", "6.8.4"; "lcr_config_idc {} is reserved (Annex A.3 Table A.5 defines multi-sequence configurations 0..=2; 3..=63 are reserved for future extensions of this specification)", agg.config_idc);
                    }
                    if is_reserved_level(agg.aggregate_level_idx) {
                        emit_err!(report, off, "lcr/aggregate-level-idx-reserved", "6.8.4"; "lcr_aggregate_level_idx {} is reserved (Annex A.4 Table A.7 reserves level indices 22..=30)", agg.aggregate_level_idx);
                    }
                    if !is_defined_max_interop(agg.max_interop) {
                        emit_err!(report, off, "lcr/max-interop-reserved", "6.8.4"; "lcr_max_interop {} is reserved (Annex A.3 Table A.3 defines interoperability points 0, 1, 2, and 15; 3..=14 are reserved)", agg.max_interop);
                    }
                }
            }
            emit_tail_error(tail, report);
        }
        Err(error) => emit_syntax_or_parse_error(error, "5.8", report),
    }
}

pub(super) fn check_content_interpretation(
    obu: &ObuEnvelope<'_>,
    result: &Result<(ContentInterpretation, Result<(), Error>), Error>,
    report: &mut ValidationReport,
) {
    let off = obu.offset;
    match result {
        Ok((ci, tail)) => {
            if ci.reserved_2bit != 0 {
                emit_warn!(report, off, "content-interpretation/reserved-bits-nonzero", "6.14"; "ci_reserved_2bit must be 0 (found {}); the value is ignored by a decoder", ci.reserved_2bit);
            }
            if let Some(c) = ci.chroma_sample_position
                && (c.top > 5 || c.bottom > 5)
            {
                emit_err!(report, off, "content-interpretation/chroma-sample-position-out-of-range", "6.14"; "ci_chroma_sample_position top {} / bottom {} must each be <= 5", c.top, c.bottom);
            }
            if let Some(ar) = ci.aspect_ratio
                && ar.aspect_ratio_idc != 255
                && ar.aspect_ratio_idc > 16
            {
                emit_err!(report, off, "content-interpretation/aspect-ratio-idc-out-of-range", "6.14"; "ci_aspect_ratio_idc {} must be <= 16 when not equal to 255", ar.aspect_ratio_idc);
            }
            emit_tail_error(tail, report);
        }
        Err(error) => emit_syntax_or_parse_error(error, "5.15", report),
    }
}
