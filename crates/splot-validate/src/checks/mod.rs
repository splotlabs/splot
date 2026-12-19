// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Stateless conformance checks over individual OBUs.

mod hls;
mod metadata;
mod sequence;
mod syntax_error;

pub(crate) use syntax_error::{payload_parse_error_diagnostic, syntax_error_diagnostic};

use splot_core::annexb::ObuEnvelope;
use splot_core::error::Error;
use splot_core::obu::{ObuPayload, ParsedObu, PayloadStatus};
use splot_core::types::ObuType;

use crate::diagnostic::{ValidationReport, check_err};

pub(crate) fn run_obu_checks(
    obu: &ObuEnvelope<'_>,
    payload: &Result<ObuPayload<'_>, Error>,
    report: &mut ValidationReport,
) {
    let h = &obu.header;
    if h.obu_type.is_reserved() {
        report.push_at(
            crate::diagnostic::Severity::Info,
            "obu-header/reserved-obu-type",
            "6.2.2",
            obu.offset,
            format!(
                "reserved obu_type {} is ignored by conformant decoders",
                h.obu_type.raw()
            ),
        );
        check_err!(!obu.payload.is_empty() && obu.payload.iter().all(|&b| b == 0) => report, obu.offset, "obu-reserved/all-zero-payload", "5.3"; "reserved OBU payload is entirely zero; AV2 § 5.3 requires at least one non-zero payload byte (including the trailing bit)");
    }
    if h.obu_type == ObuType::Msdo {
        hls::check_msdo_layers(obu, report);
    }
    match payload {
        Ok(ObuPayload { syntax, tail }) => {
            if let PayloadStatus::Parsed(syntax) = syntax {
                check_syntax(obu, syntax, report);
            }
            if let Some(Err(err)) = tail
                && let Some(d) = syntax_error_diagnostic(err)
            {
                report.push(d);
            }
        }
        Err(err) => {
            if let Some(section) = payload_section(h.obu_type) {
                report.push(
                    syntax_error_diagnostic(err)
                        .unwrap_or_else(|| payload_parse_error_diagnostic(err, section)),
                );
            }
        }
    }
    let (is_g, m, t, name, off) = (
        h.extended_layer_id.is_global(),
        h.embedded_layer_id.get(),
        h.temporal_layer_id.get(),
        h.obu_type.spec_name(),
        obu.offset,
    );
    check_err!(h.obu_type.requires_global_xlayer() && !is_g => report, off, "obu-header/global-xlayer-required", "6.2.2"; "{name} requires obu_xlayer_id == GLOBAL_XLAYER_ID (31), found {}", h.extended_layer_id.get());
    check_err!(is_g && (m != 0 || t != 0) => report, off, "obu-header/global-xlayer-requires-base-layers", "6.2.2"; "obu_xlayer_id == GLOBAL_XLAYER_ID requires obu_mlayer_id and obu_tlayer_id == 0 (found mlayer={m}, tlayer={t})");
    check_err!(is_g && !h.obu_type.permits_global_xlayer() => report, off, "obu-header/global-xlayer-allowed-types", "6.2.2"; "{name} is not permitted to use obu_xlayer_id == GLOBAL_XLAYER_ID");
    check_err!(h.obu_type.requires_base_temporal_and_embedded_layer() && (t != 0 || m != 0) => report, off, "obu-header/base-layer-only-types", "6.2.2"; "{name} requires obu_tlayer_id and obu_mlayer_id == 0 (found tlayer={t}, mlayer={m})");
    check_err!(h.obu_type.requires_base_temporal_layer() && t != 0 => report, off, "obu-header/temporal-layer-zero-only-types", "6.2.2"; "{name} requires obu_tlayer_id == 0 (found {t})");
}

fn check_syntax(obu: &ObuEnvelope<'_>, syntax: &ParsedObu, report: &mut ValidationReport) {
    use ParsedObu as S;
    match syntax {
        S::SequenceHeader(h) => {
            if let Some(p) = h.tile.as_ref().and_then(|t| t.params.as_ref()) {
                sequence::check_tile_params(p, obu, report);
            }
        }
        S::Msdo(msdo) => hls::check_msdo(obu, msdo, report),
        S::MultiFrameHeader(mfh) => hls::check_multi_frame_header(obu, mfh, report),
        S::LayerConfigurationRecord(r) => hls::check_layer_config_record(obu, r, report),
        S::ContentInterpretation(ci) => hls::check_content_interpretation(obu, ci, report),
        S::MetadataShort(m) => metadata::check_metadata_short(obu, m, report),
        S::MetadataGroup(g) => metadata::check_metadata_group(obu, g, report),
        _ => {}
    }
}

/// The syntax section of a payload whose parse error is a finding. The frame header checks report
/// the errors of frame OBUs.
const fn payload_section(ty: ObuType) -> Option<&'static str> {
    Some(match ty {
        ObuType::SequenceHeader => "5.4",
        ObuType::Msdo => "5.6",
        ObuType::MultiFrameHeader => "5.7",
        ObuType::LayerConfigurationRecord => "5.8",
        ObuType::AtlasSegment => "5.9",
        ObuType::OperatingPointSet => "5.10",
        ObuType::BufferRemovalTiming => "5.12",
        ObuType::QuantizationMatrix => "5.13",
        ObuType::FilmGrain => "5.14",
        ObuType::ContentInterpretation => "5.15",
        ObuType::Padding => "5.16",
        ObuType::MetadataShort => "5.17.2",
        ObuType::MetadataGroup => "5.17.3",
        _ => return None,
    })
}
