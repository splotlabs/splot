// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Stateless high-level-syntax OBU checks: MSDO, multi-frame header, layer
//! configuration record, and content interpretation (AV2 § 5.6 – § 5.15).
//! Cross-OBU stateful checks live in [`crate::context`].

use splot_core::annexb::ObuEnvelope;
use splot_core::error::Error;
use splot_core::headers::content_interpretation::ContentInterpretation;
use splot_core::headers::layer_config_record::LayerConfigurationRecord;
use splot_core::hls::{MultiFrameHeader, MultistreamDecoderOperation};

use super::{emit_tail_error, payload_parse_error_diagnostic, syntax_error_diagnostic};
use crate::diagnostic::{Diagnostic, ValidationReport};

/// `OBU_MSDO` layer-id and `num_streams_minus_2` constraints (AV2 § 6.6).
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
        report.push(
            Diagnostic::error(
                "msdo/non-global-layer-id",
                format!(
                    "OBU_MSDO requires obu_tlayer_id == 0, obu_mlayer_id == 0, and \
                     obu_xlayer_id == GLOBAL_XLAYER_ID (found tlayer={}, mlayer={}, xlayer={})",
                    header.temporal_layer_id.get(),
                    header.embedded_layer_id.get(),
                    header.extended_layer_id.get()
                ),
            )
            .with_spec_section("6.6")
            .with_byte_offset(obu.offset),
        );
    }

    match result {
        Ok((msdo, tail)) => {
            if msdo.num_streams_minus_2 > 2 {
                report.push(
                    Diagnostic::error(
                        "msdo/too-many-streams",
                        format!(
                            "num_streams_minus_2 {} must not exceed 2",
                            msdo.num_streams_minus_2
                        ),
                    )
                    .with_spec_section("6.6")
                    .with_byte_offset(obu.offset),
                );
            }
            for (i, sub) in msdo.sub_streams().iter().enumerate() {
                if msdo.multistream_profile_idc.get() < sub.sub_stream_max_profile {
                    report.push(
                        Diagnostic::error(
                            "msdo/profile-below-substream-max",
                            format!(
                                "multistream_profile_idc {} is below \
                                 sub_stream_max_profile[{i}] {} (§ 6.6: \
                                 multistream_profile_idc must be >= every \
                                 sub_stream_max_profile[i])",
                                msdo.multistream_profile_idc.get(),
                                sub.sub_stream_max_profile
                            ),
                        )
                        .with_spec_section("6.6")
                        .with_byte_offset(obu.offset),
                    );
                }
            }
            if splot_core::level::is_reserved_level(msdo.multistream_level_idx) {
                report.push(
                    Diagnostic::error(
                        "annex-a/level-reserved",
                        format!(
                            "multistream_level_idx {} is reserved by Table A.7.",
                            msdo.multistream_level_idx
                        ),
                    )
                    .with_spec_section("A.4")
                    .with_byte_offset(obu.offset),
                );
            }
            if msdo.multistream_profile_idc.is_reserved() {
                report.push(
                    Diagnostic::error(
                        "annex-a/profile-reserved",
                        format!(
                            "multistream_profile_idc {} is reserved (5..=30); it conforms \
                             to no AV2 profile defined in this version of the specification \
                             (§ 6.6 binds its value space to seq_profile_idc / Annex A.2 \
                             Table A.1; the spec's \"Table A.4\" cross-reference is an \
                             erratum)",
                            msdo.multistream_profile_idc.get()
                        ),
                    )
                    .with_spec_section("A.2")
                    .with_byte_offset(obu.offset),
                );
            }
            emit_tail_error(tail, report);
        }
        Err(error) => report.push(payload_parse_error_diagnostic(error, "5.6")),
    }
}

/// `OBU_MULTI_FRAME_HEADER` local id ranges (AV2 § 5.7 / § 6.4.1).
pub(super) fn check_multi_frame_header(
    obu: &ObuEnvelope<'_>,
    result: &Result<(Box<MultiFrameHeader>, Result<(), Error>), Error>,
    report: &mut ValidationReport,
) {
    match result {
        Ok((mfh, tail)) => {
            if !mfh.seq_header_id_in_range() {
                report.push(
                    Diagnostic::error(
                        "mfh/seq-header-id-out-of-range",
                        format!(
                            "mfh_seq_header_id {} must be less than MAX_SEQ_NUM (16)",
                            mfh.mfh_seq_header_id
                        ),
                    )
                    .with_spec_section("6.4.1")
                    .with_byte_offset(obu.offset),
                );
            }
            if !mfh.mfh_id_in_range() {
                report.push(
                    Diagnostic::error(
                        "mfh/id-out-of-range",
                        format!("mfhId {} must be less than MAX_MFH_NUM (16)", mfh.mfh_id()),
                    )
                    .with_spec_section("5.7")
                    .with_byte_offset(obu.offset),
                );
            }
            emit_tail_error(tail, report);
        }
        Err(error) => report.push(payload_parse_error_diagnostic(error, "5.7")),
    }
}

/// `OBU_LAYER_CONFIGURATION_RECORD` syntax and local semantics (AV2 § 5.8 / § 6.8).
pub(super) fn check_layer_config_record(
    obu: &ObuEnvelope<'_>,
    result: &Result<(Box<LayerConfigurationRecord>, Result<(), Error>), Error>,
    report: &mut ValidationReport,
) {
    match result {
        Ok((record, tail)) => {
            if record.has_nonzero_reserved_bits() {
                report.push(
                    Diagnostic::warning(
                        "lcr/reserved-bits-nonzero",
                        "a layer configuration record reserved-zero field is non-zero; \
                         the value is ignored by a decoder",
                    )
                    .with_spec_section("6.8")
                    .with_byte_offset(obu.offset),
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

/// Checks the locally decidable § 6.8.2 / § 6.8.3 / § 6.8.4 layer-configuration-record
/// id, map, and aggregate-info value-space constraints on a parsed record.
fn check_layer_config_record_semantics(
    record: &LayerConfigurationRecord,
    obu: &ObuEnvelope<'_>,
    report: &mut ValidationReport,
) {
    match record {
        LayerConfigurationRecord::Global(global) => {
            if global.global_config_record_id == 0 {
                report.push(
                    Diagnostic::error(
                        "lcr/global-id-out-of-range",
                        "lcr_global_config_record_id must be in the range 1 to 7 (found 0)",
                    )
                    .with_spec_section("6.8.2")
                    .with_byte_offset(obu.offset),
                );
            }
            if global.xlayer_map == 0 {
                report.push(
                    Diagnostic::error(
                        "lcr/xlayer-map-empty",
                        "lcr_xlayer_map must be in the range 1 to (1 << 31) - 1 (found 0)",
                    )
                    .with_spec_section("6.8.2")
                    .with_byte_offset(obu.offset),
                );
            }
            if global.dependent_xlayers_flag {
                report.push(
                    Diagnostic::warning(
                        "lcr/dependent-xlayers-flag-nonzero",
                        "lcr_dependent_xlayers_flag must be 0; the value is ignored by a decoder",
                    )
                    .with_spec_section("6.8.2")
                    .with_byte_offset(obu.offset),
                );
            }
            if let Some(aggregate) = global.aggregate_info.as_ref() {
                if !splot_core::level::is_defined_config_idc(aggregate.config_idc) {
                    report.push(
                        Diagnostic::error(
                            "lcr/config-idc-reserved",
                            format!(
                                "lcr_config_idc {} is reserved (Annex A.3 Table A.5 defines \
                                 multi-sequence configurations 0..=2; 3..=63 are reserved for \
                                 future extensions of this specification)",
                                aggregate.config_idc
                            ),
                        )
                        .with_spec_section("6.8.4")
                        .with_byte_offset(obu.offset),
                    );
                }
                if splot_core::level::is_reserved_level(aggregate.aggregate_level_idx) {
                    report.push(
                        Diagnostic::error(
                            "lcr/aggregate-level-idx-reserved",
                            format!(
                                "lcr_aggregate_level_idx {} is reserved (Annex A.4 Table A.7 \
                                 reserves level indices 22..=30)",
                                aggregate.aggregate_level_idx
                            ),
                        )
                        .with_spec_section("6.8.4")
                        .with_byte_offset(obu.offset),
                    );
                }
                if !splot_core::level::is_defined_max_interop(aggregate.max_interop) {
                    report.push(
                        Diagnostic::error(
                            "lcr/max-interop-reserved",
                            format!(
                                "lcr_max_interop {} is reserved (Annex A.3 Table A.3 defines \
                                 interoperability points 0, 1, 2, and 15; 3..=14 are reserved)",
                                aggregate.max_interop
                            ),
                        )
                        .with_spec_section("6.8.4")
                        .with_byte_offset(obu.offset),
                    );
                }
            }
        }
        LayerConfigurationRecord::Local(local) if local.local_id == 0 => {
            report.push(
                Diagnostic::error("lcr/local-id-zero", "lcr_local_id must not be equal to 0")
                    .with_spec_section("6.8.3")
                    .with_byte_offset(obu.offset),
            );
        }
        _ => {}
    }
}

/// `OBU_CONTENT_INTERPRETATION` local syntax checks (AV2 § 5.15 / § 6.14).
pub(super) fn check_content_interpretation(
    obu: &ObuEnvelope<'_>,
    result: &Result<(ContentInterpretation, Result<(), Error>), Error>,
    report: &mut ValidationReport,
) {
    match result {
        Ok((content_interpretation, tail)) => {
            if content_interpretation.reserved_2bit != 0 {
                report.push(
                    Diagnostic::warning(
                        "content-interpretation/reserved-bits-nonzero",
                        format!(
                            "ci_reserved_2bit must be 0 (found {}); the value is ignored by a \
                             decoder",
                            content_interpretation.reserved_2bit
                        ),
                    )
                    .with_spec_section("6.14")
                    .with_byte_offset(obu.offset),
                );
            }
            if let Some(chroma) = content_interpretation.chroma_sample_position
                && (chroma.top > 5 || chroma.bottom > 5)
            {
                report.push(
                    Diagnostic::error(
                        "content-interpretation/chroma-sample-position-out-of-range",
                        format!(
                            "ci_chroma_sample_position top {} / bottom {} must each be <= 5",
                            chroma.top, chroma.bottom
                        ),
                    )
                    .with_spec_section("6.14")
                    .with_byte_offset(obu.offset),
                );
            }
            if let Some(aspect_ratio) = content_interpretation.aspect_ratio
                && aspect_ratio.aspect_ratio_idc != 255
                && aspect_ratio.aspect_ratio_idc > 16
            {
                report.push(
                    Diagnostic::error(
                        "content-interpretation/aspect-ratio-idc-out-of-range",
                        format!(
                            "ci_aspect_ratio_idc {} must be <= 16 when not equal to 255",
                            aspect_ratio.aspect_ratio_idc
                        ),
                    )
                    .with_spec_section("6.14")
                    .with_byte_offset(obu.offset),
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
