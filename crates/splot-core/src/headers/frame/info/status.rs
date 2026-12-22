// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Parse-result vocabulary for the AV2 § 5.18.2 frame-header core parser.

pub_enums! {
    /// How much of `frame_header_info()` was consumed (AV2 § 5.18.2).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[non_exhaustive]
    pub enum FrameHeaderParseStatus {
        /// Only the fields before the sequence header activation are parsed.
        ActivationFieldsOnly,
        /// The header shows an existing frame and is complete.
        ShowExistingFrameComplete,
        /// The header of an intra frame is complete.
        IntraHeaderComplete,
        /// The header of an inter frame is complete.
        InterHeaderComplete,
        /// The data ends in the loop filter parameters of an intra frame.
        StoppedInsideFilterParams,
        /// The data ends after the CCSO parameters of an intra frame.
        StoppedInsideIntraTail,
        /// The data ends in the film grain syntax of a shown existing frame.
        StoppedInsideShowExistingFrame,
        /// The data ends in the header of an inter frame.
        StoppedInsideInterControl,
        /// The parser stopped at syntax or state that is not available.
        UnsupportedUntilFeature {
            /// Feature ID of the missing part.
            feature_id: &'static str,
        },
    }
    /// `FrameType` for the paths the core parser derives (AV2 § 5.18.2).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[non_exhaustive]
    #[expect(missing_docs, reason = "the variants are the `FrameType` values of § 5.18.2")]
    pub enum FrameType { Key, Inter, IntraOnly, Switch }
    /// How a show-existing-frame OBU's `trailing_bits()` boundary resolved (§ 5.2.1 / § 5.2.3).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[non_exhaustive]
    pub enum SefTrailingBits {
        /// A 1 bit and then only 0 bits.
        Valid,
        /// No bits are left.
        Empty,
        /// The first bit is not 1.
        MissingOneBit,
        /// A bit after the first one is not 0.
        ZeroBitNotZero,
    }
}
enum_labels! {
    /// Returns a stable snake-case label for tools and JSON output.
    FrameHeaderParseStatus.label {
        Self::ActivationFieldsOnly => "activation_fields_only",
        Self::ShowExistingFrameComplete => "show_existing_frame_complete",
        Self::IntraHeaderComplete => "intra_header_complete",
        Self::InterHeaderComplete => "inter_header_complete",
        Self::StoppedInsideFilterParams => "stopped_inside_filter_params",
        Self::StoppedInsideIntraTail => "stopped_inside_intra_tail",
        Self::StoppedInsideShowExistingFrame => "stopped_inside_show_existing_frame",
        Self::StoppedInsideInterControl => "stopped_inside_inter_control",
        Self::UnsupportedUntilFeature { .. } => "unsupported_until_feature",
    }
    /// Returns a stable snake-case label for tools and JSON output.
    FrameType.label { Self::Key => "key", Self::Inter => "inter", Self::IntraOnly => "intra_only", Self::Switch => "switch" }
    /// Stable snake-case label for tools and diagnostics.
    SefTrailingBits.label { Self::Valid => "valid", Self::Empty => "empty", Self::MissingOneBit => "missing_one_bit", Self::ZeroBitNotZero => "zero_bit_not_zero" }
}
impl FrameHeaderParseStatus {
    /// Whether the status records EOF in modeled syntax rather than a coverage stop.
    pub const fn is_truncated_in_modeled_region(self) -> bool {
        matches!(
            self,
            Self::StoppedInsideFilterParams
                | Self::StoppedInsideIntraTail
                | Self::StoppedInsideShowExistingFrame
                | Self::StoppedInsideInterControl
        )
    }
}
impl SefTrailingBits {
    /// Human-readable description of the § 5.2.3 / § 6.2.3 violation, or `None` for `Valid`.
    pub const fn violation_message(self) -> Option<&'static str> {
        match self {
            Self::Valid => None,
            Self::Empty => Some(
                "the OBU payload ended with no trailing_bits() — there was no trailing_one_bit \
                 after the show-existing-frame film_grain_config() (a grain_seed short by one bit \
                 consumes the marker)",
            ),
            Self::MissingOneBit => Some(
                "the first bit after the show-existing-frame frame header was not the \
                 required trailing_one_bit == 1",
            ),
            Self::ZeroBitNotZero => {
                Some("a trailing_zero_bit after the show-existing-frame trailing_one_bit was not 0")
            }
        }
    }
}
