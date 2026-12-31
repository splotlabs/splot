// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Library-owned diagnostic adaptation for decode results.

use crate::{
    DecodeDiagnostic, DecodeError as E, DecodeLimitName, DecodeSeverity,
    UNSUPPORTED_FEATURE_RULE_ID,
};
use DecodeDiagnosticDetails as D;

/// Stable rule id for malformed decode-source diagnostics.
pub const MALFORMED_SOURCE_RULE_ID: &str = "decode/malformed-source";
/// Stable rule id for decode resource-limit diagnostics.
pub const RESOURCE_LIMIT_RULE_ID: &str = "decode/resource-limit";
/// Stable rule id for decode output serialization/publication diagnostics.
pub const OUTPUT_ERROR_RULE_ID: &str = "decode/output-error";
/// Stable rule id for an output picture that differs from its decoded frame hash.
pub const FRAME_HASH_MISMATCH_RULE_ID: &str = "decode/frame-hash-mismatch";

pub_structs! {
    /// Diagnostic plus typed details for one `splot decode` result.
    #[derive(Clone, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub struct DecodeDiagnosticReport {
        /// Rule id, severity, spec section and message, common to all reports.
        pub diagnostic: DecodeDiagnostic,
        /// Fields that depend on the rule id.
        pub details: DecodeDiagnosticDetails,
    }
    /// Details for `decode/malformed-source`.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct DecodeMalformedSourceDetails {
        /// Label from [`DecodeSourceIssueKind::as_str`](crate::DecodeSourceIssueKind::as_str).
        pub source_issue_kind: &'static str,
        /// More specific rule id of the failed check; `None` when the check has none.
        pub parser_rule_id: Option<&'static str>,
        /// Byte offset of the issue in the source; `None` when it is unknown.
        pub byte_offset: Option<u64>,
        /// Zero-based index of the IVF frame record; `None` when the issue does not belong to one.
        pub frame_index: Option<usize>,
        /// Message of the failed check.
        pub parser_message: String,
    }
    /// Details for `decode/resource-limit`.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct DecodeResourceLimitDetails {
        /// Label from [`DecodeLimitName::as_str`].
        pub limit_name: &'static str,
        /// Configured maximum; `None` when the value overflowed or the host cannot allocate it.
        pub limit: Option<u64>,
        /// Value that the check rejected; `None` when its calculation overflowed.
        pub actual: Option<u64>,
        /// Unit label of `limit` and `actual`: `bytes`, `count` or `luma_samples`.
        pub unit: &'static str,
    }
    /// Details for structure-level `decode/unsupported-feature`.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct DecodeUnsupportedStructureDetails {
        /// Label from [`DecodeUnsupportedReason::as_str`](crate::DecodeUnsupportedReason::as_str).
        pub unsupported_reason: &'static str,
        /// AV2 name of the OBU type.
        pub obu_type: &'static str,
        /// Byte offset of the OBU header in the source.
        pub byte_offset: u64,
    }
    /// Details for runtime-tier `decode/unsupported-feature`.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct DecodeUnsupportedFeatureDetails {
        /// Label from [`DecodeUnsupportedFeature::reason`](crate::DecodeUnsupportedFeature::reason).
        pub unsupported_reason: &'static str,
        /// Byte offset of the OBU that needs the feature; `None` when it is unknown.
        pub byte_offset: Option<u64>,
    }
    /// Details for `decode/output-error`.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct DecodeOutputErrorDetails {
        /// Label from [`DecodeOutputOperation::as_str`](crate::DecodeOutputOperation::as_str), or the caller's own label.
        pub operation: &'static str,
        /// Category of the underlying error; the decoder uses `y4m`, `frame_set` and `io`.
        pub source_kind: &'static str,
        /// Message of the underlying error.
        pub source_message: String,
    }
}
pub_enums! {
    /// Case-specific structured diagnostic fields.
    #[derive(Clone, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum DecodeDiagnosticDetails {
        /// The rule is [`MALFORMED_SOURCE_RULE_ID`].
        MalformedSource(DecodeMalformedSourceDetails),
        /// The rule is [`RESOURCE_LIMIT_RULE_ID`].
        ResourceLimit(DecodeResourceLimitDetails),
        /// The rule is [`UNSUPPORTED_FEATURE_RULE_ID`], found in the OBU structure of the stream.
        UnsupportedStructure(DecodeUnsupportedStructureDetails),
        /// The rule is [`UNSUPPORTED_FEATURE_RULE_ID`], found while decoding a frame.
        UnsupportedFeature(DecodeUnsupportedFeatureDetails),
        /// The rule is [`OUTPUT_ERROR_RULE_ID`].
        OutputError(DecodeOutputErrorDetails),
        /// The rule is [`FRAME_HASH_MISMATCH_RULE_ID`].
        FrameHashMismatch(crate::DecodeFrameHashMismatch),
    }
}
macro_rules! diag_fns {
    ($( $(#[$m:meta])* $vis:vis $(const)? fn $n:ident ($($a:tt)*) -> $t:ty => $b:block )*) => {
        $($( #[$m] )* $vis fn $n ($($a)*) -> $t $b)*
    };
}
impl DecodeDiagnosticReport {
    diag_fns! {
        /// Converts a user-facing decode error into a structured diagnostic report.
        #[must_use]
        pub fn from_decode_error(error: &E) -> Option<Self> => {
            let (rule_id, spec_section, message, details) = match error {
                E::MalformedSource { issue } => (
                    MALFORMED_SOURCE_RULE_ID, issue.spec_section(), "decode source is malformed and could not be parsed.",
                    D::MalformedSource(DecodeMalformedSourceDetails {
                        source_issue_kind: issue.kind().as_str(), parser_rule_id: issue.rule_id(),
                        byte_offset: issue.offset().map(splot_core::span::ByteOffset::get),
                        frame_index: issue.frame_index(), parser_message: issue.message().to_owned(),
                    }),
                ),
                E::Limit { source } => {
                    let (name, check) = (source.name(), source.check());
                    (
                        RESOURCE_LIMIT_RULE_ID, resource_limit_spec_section(name),
                        "decode planning stopped because a configured resource limit was exceeded.",
                        D::ResourceLimit(DecodeResourceLimitDetails {
                            limit_name: name.as_str(), limit: check.and_then(|c| c.threshold().max_value()),
                            actual: source.actual(), unit: check.map_or_else(|| name.unit().as_str(), |c| c.unit().as_str()),
                        }),
                    )
                }
                E::UnsupportedStructure { unsupported: u } => (
                    UNSUPPORTED_FEATURE_RULE_ID, Some(u.spec_section()), u.message(),
                    D::UnsupportedStructure(DecodeUnsupportedStructureDetails {
                        unsupported_reason: u.reason().as_str(), obu_type: u.obu_type().spec_name(), byte_offset: u.offset().get(),
                    }),
                ),
                E::UnsupportedFeature { unsupported: u } => (
                    UNSUPPORTED_FEATURE_RULE_ID, Some(u.spec_section()), u.message(),
                    D::UnsupportedFeature(DecodeUnsupportedFeatureDetails {
                        unsupported_reason: u.reason(), byte_offset: u.byte_offset().map(splot_core::span::ByteOffset::get),
                    }),
                ),
                E::FrameHash { source } => (
                    FRAME_HASH_MISMATCH_RULE_ID, Some("6.16.13"), "a decoded frame differs from the hash that the stream carries for it.",
                    D::FrameHashMismatch(**source),
                ),
                E::Output { source } => return Some(Self::output_error(DecodeOutputErrorDetails {
                    operation: source.operation().as_str(), source_kind: source.source_kind(), source_message: source.source_message(),
                })),
                E::Pool { .. } | E::QueueReservation { .. } | E::HeaderState { .. } | E::Reconstruction { .. }
                | E::ReferenceState { .. } | E::Input { .. } | E::State { .. } | E::UnsupportedBackend { .. }
                | E::InvalidTemporalSelection { .. } | E::InvalidEmbeddedSelection { .. }
                | E::InvalidExtendedSelection { .. } | E::InvalidOperatingPointSelection { .. } => return None,
            };
            Some(Self { diagnostic: DecodeDiagnostic { rule_id, severity: DecodeSeverity::Error, spec_section, message }, details })
        }
        /// Reports a failed output operation of the decoder or of its caller, for example the creation of the output file.
        #[must_use]
        pub fn output_error(details: DecodeOutputErrorDetails) -> Self => {
            Self {
                diagnostic: DecodeDiagnostic { rule_id: OUTPUT_ERROR_RULE_ID, severity: DecodeSeverity::Error, spec_section: None, message: "decode output could not be serialized or written." },
                details: D::OutputError(details),
            }
        }
    }
}
const fn resource_limit_spec_section(name: DecodeLimitName) -> Option<&'static str> {
    use DecodeLimitName as N;
    match name {
        N::MaxInputBytes | N::MaxIvfFrameRecords => None,
        N::MaxObus => Some("5.2.1"),
        N::MaxLoopRestorationSourceReads => Some("7.20.2"),
        _ => Some("7.1"),
    }
}
#[cfg(test)]
mod tests;
