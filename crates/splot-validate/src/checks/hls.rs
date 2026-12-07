// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Stateless high-level-syntax OBU checks: MSDO, multi-frame header, layer configuration record, and content interpretation (AV2 § 5.6 – § 5.15).

use splot_core::annexb::ObuEnvelope;
use splot_core::error::Error;
use splot_core::headers::content_interpretation::ContentInterpretation;
use splot_core::headers::layer_config_record::LayerConfigurationRecord;
use splot_core::hls::{MultiFrameHeader, MultistreamDecoderOperation};
use splot_core::hls_state::lcr::{LcrViolation, validate_lcr_record};

use super::{emit_tail_error, payload_parse_error_diagnostic, syntax_error_diagnostic};
use crate::diagnostic::ValidationReport;

pub(super) fn check_msdo(
    obu: &ObuEnvelope<'_>,
    result: &Result<(MultistreamDecoderOperation, Result<(), Error>), Error>,
    report: &mut ValidationReport,
) {
    let header = &obu.header;
    if header.temporal_layer_id.get() != 0
        || header.embedded_layer_id.get() != 0
        || !header.extended_layer_id.is_global()
    {
        report.err(
            "msdo/non-global-layer-id",
            "6.6",
            obu.offset,
            format!(
                "OBU_MSDO requires obu_tlayer_id == 0, obu_mlayer_id == 0, and obu_xlayer_id == GLOBAL_XLAYER_ID (found tlayer={}, mlayer={}, xlayer={})",
                header.temporal_layer_id.get(),
                header.embedded_layer_id.get(),
                header.extended_layer_id.get()
            ),
        );
    }
    match result {
        Ok((msdo, tail)) => {
            if msdo.num_streams_minus_2 > 2 {
                report.err(
                    "msdo/too-many-streams",
                    "6.6",
                    obu.offset,
                    format!(
                        "num_streams_minus_2 {} must not exceed 2",
                        msdo.num_streams_minus_2
                    ),
                );
            }
            for (i, sub) in msdo.sub_streams().iter().enumerate() {
                if msdo.multistream_profile_idc.get() < sub.sub_stream_max_profile {
                    report.err(
                        "msdo/profile-below-substream-max",
                        "6.6",
                        obu.offset,
                        format!(
                            "multistream_profile_idc {} is below sub_stream_max_profile[{i}] {} (§ 6.6: multistream_profile_idc must be >= every sub_stream_max_profile[i])",
                            msdo.multistream_profile_idc.get(),
                            sub.sub_stream_max_profile
                        ),
                    );
                }
            }
            if splot_core::level::is_reserved_level(msdo.multistream_level_idx) {
                report.err(
                    "annex-a/level-reserved",
                    "A.4",
                    obu.offset,
                    format!(
                        "multistream_level_idx {} is reserved by Table A.7.",
                        msdo.multistream_level_idx
                    ),
                );
            }
            if msdo.multistream_profile_idc.is_reserved() {
                report.err(
                    "annex-a/profile-reserved",
                    "A.2",
                    obu.offset,
                    format!(
                        "multistream_profile_idc {} is reserved (5..=30); it conforms to no AV2 profile defined in this version of the specification (§ 6.6 binds its value space to seq_profile_idc / Annex A.2 Table A.1; the spec's \"Table A.4\" cross-reference is an erratum)",
                        msdo.multistream_profile_idc.get()
                    ),
                );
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
    match result {
        Ok((mfh, tail)) => {
            if !mfh.seq_header_id_in_range() {
                report.err(
                    "mfh/seq-header-id-out-of-range",
                    "6.4.1",
                    obu.offset,
                    format!(
                        "mfh_seq_header_id {} must be less than MAX_SEQ_NUM (16)",
                        mfh.mfh_seq_header_id
                    ),
                );
            }
            if !mfh.mfh_id_in_range() {
                report.err(
                    "mfh/id-out-of-range",
                    "5.7",
                    obu.offset,
                    format!("mfhId {} must be less than MAX_MFH_NUM (16)", mfh.mfh_id()),
                );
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
    match result {
        Ok((record, tail)) => {
            if record.has_nonzero_reserved_bits() {
                report.warn(
                    "lcr/reserved-bits-nonzero",
                    "6.8",
                    obu.offset,
                    "a layer configuration record reserved-zero field is non-zero; the value is ignored by a decoder",
                );
            }
            check_layer_config_record_semantics(record, obu, report);
            emit_tail_error(tail, report);
        }
        Err(error) => report.push(
            syntax_error_diagnostic(error)
                .unwrap_or_else(|| payload_parse_error_diagnostic(error, "5.8")),
        ),
    }
}

fn check_layer_config_record_semantics(
    record: &LayerConfigurationRecord,
    obu: &ObuEnvelope<'_>,
    report: &mut ValidationReport,
) {
    validate_lcr_record(record, |violation| match violation {
        LcrViolation::GlobalIdOutOfRange(_) => report.err(
            "lcr/global-id-out-of-range",
            "6.8.2",
            obu.offset,
            "lcr_global_config_record_id must be in the range 1 to 7 (found 0)",
        ),
        LcrViolation::GlobalXLayerMapInvalid(0) => report.err(
            "lcr/xlayer-map-empty",
            "6.8.2",
            obu.offset,
            "lcr_xlayer_map must be in the range 1 to (1 << 31) - 1 (found 0)",
        ),
        LcrViolation::GlobalXLayerMapInvalid(_) => {}
        LcrViolation::LocalIdZero => report.err(
            "lcr/local-id-zero",
            "6.8.3",
            obu.offset,
            "lcr_local_id must not be equal to 0",
        ),
    });
    if let LayerConfigurationRecord::Global(global) = record {
        if global.dependent_xlayers_flag {
            report.warn(
                "lcr/dependent-xlayers-flag-nonzero",
                "6.8.2",
                obu.offset,
                "lcr_dependent_xlayers_flag must be 0; the value is ignored by a decoder",
            );
        }
        if let Some(aggregate) = global.aggregate_info.as_ref() {
            if !splot_core::level::is_defined_config_idc(aggregate.config_idc) {
                report.err(
                    "lcr/config-idc-reserved",
                    "6.8.4",
                    obu.offset,
                    format!(
                        "lcr_config_idc {} is reserved (Annex A.3 Table A.5 defines multi-sequence configurations 0..=2; 3..=63 are reserved for future extensions of this specification)",
                        aggregate.config_idc
                    ),
                );
            }
            if splot_core::level::is_reserved_level(aggregate.aggregate_level_idx) {
                report.err(
                    "lcr/aggregate-level-idx-reserved",
                    "6.8.4",
                    obu.offset,
                    format!(
                        "lcr_aggregate_level_idx {} is reserved (Annex A.4 Table A.7 reserves level indices 22..=30)",
                        aggregate.aggregate_level_idx
                    ),
                );
            }
            if !splot_core::level::is_defined_max_interop(aggregate.max_interop) {
                report.err(
                    "lcr/max-interop-reserved",
                    "6.8.4",
                    obu.offset,
                    format!(
                        "lcr_max_interop {} is reserved (Annex A.3 Table A.3 defines interoperability points 0, 1, 2, and 15; 3..=14 are reserved)",
                        aggregate.max_interop
                    ),
                );
            }
        }
    }
}

pub(super) fn check_content_interpretation(
    obu: &ObuEnvelope<'_>,
    result: &Result<(ContentInterpretation, Result<(), Error>), Error>,
    report: &mut ValidationReport,
) {
    match result {
        Ok((content_interpretation, tail)) => {
            if content_interpretation.reserved_2bit != 0 {
                report.warn(
                    "content-interpretation/reserved-bits-nonzero",
                    "6.14",
                    obu.offset,
                    format!(
                        "ci_reserved_2bit must be 0 (found {}); the value is ignored by a decoder",
                        content_interpretation.reserved_2bit
                    ),
                );
            }
            if let Some(chroma) = content_interpretation.chroma_sample_position
                && (chroma.top > 5 || chroma.bottom > 5)
            {
                report.err(
                    "content-interpretation/chroma-sample-position-out-of-range",
                    "6.14",
                    obu.offset,
                    format!(
                        "ci_chroma_sample_position top {} / bottom {} must each be <= 5",
                        chroma.top, chroma.bottom
                    ),
                );
            }
            if let Some(aspect_ratio) = content_interpretation.aspect_ratio
                && aspect_ratio.aspect_ratio_idc != 255
                && aspect_ratio.aspect_ratio_idc > 16
            {
                report.err(
                    "content-interpretation/aspect-ratio-idc-out-of-range",
                    "6.14",
                    obu.offset,
                    format!(
                        "ci_aspect_ratio_idc {} must be <= 16 when not equal to 255",
                        aspect_ratio.aspect_ratio_idc
                    ),
                );
            }
            emit_tail_error(tail, report);
        }
        Err(error) => report.push(
            syntax_error_diagnostic(error)
                .unwrap_or_else(|| payload_parse_error_diagnostic(error, "5.15")),
        ),
    }
}
