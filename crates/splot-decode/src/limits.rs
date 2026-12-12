// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Source-backed resource-limit API for decode planning and runtime.

use core::{fmt, num::NonZeroU64};

use splot_recon::Y4mFrameRate;

use crate::{
    EmbeddedLayerSelection, ExtendedLayerSelection, OperatingPointSelection, TemporalLayerSelection,
};

const MAX_HOST_ALLOCATION_LEN: u64 = isize::MAX as u64;

macro_rules! decode_option_accessors {
    ($($field:ident, $with:ident, $ty:ty, $get_doc:literal, $with_doc:literal;)*) => {
        $(
            #[doc = $get_doc]
            #[must_use]
            pub const fn $field(self) -> $ty { self.$field }

            #[doc = $with_doc]
            #[must_use]
            pub const fn $with(mut self, value: $ty) -> Self {
                self.$field = value;
                self
            }
        )*
    };
}

macro_rules! decode_limit_table {
    ($(
        $variant:ident => $get:ident, $with:ident, $str:literal, $unit:ident, $vdoc:literal, $gdoc:literal, $wdoc:literal;
    )*) => {
        /// Stable typed name for a configured decode resource limit.
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        #[non_exhaustive]
        #[repr(u8)]
        pub enum DecodeLimitName {
            $(#[doc = $vdoc] $variant,)*
        }
        impl DecodeLimitName {
            /// Stable list of every decode resource limit name.
            pub const ALL: [Self; 15] = [$(Self::$variant),*];

            /// Returns the stable snake_case name used in policy surfaces.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $str),* }
            }

            /// Returns the unit for measured values compared against this limit.
            #[must_use]
            pub const fn unit(self) -> DecodeLimitUnit {
                match self { $(Self::$variant => DecodeLimitUnit::$unit),* }
            }
        }
        impl DecodeLimits {
            $(
                #[doc = $gdoc]
                #[must_use]
                pub const fn $get(self) -> DecodeLimitThreshold {
                    self.threshold(DecodeLimitName::$variant)
                }

                #[doc = $wdoc]
                #[must_use]
                pub const fn $with(self, threshold: DecodeLimitThreshold) -> Self {
                    self.with_limit(DecodeLimitName::$variant, threshold)
                }
            )*
        }
    };
}

/// Runtime decoder options supplied by the caller.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DecodeOptions {
    limits: DecodeLimits,
    output_frame_limit: Option<NonZeroU64>,
    y4m_frame_rate_override: Option<Y4mFrameRate>,
    skip_film_grain: bool,
    independent_input: bool,
    temporal_layer_selection: TemporalLayerSelection,
    embedded_layer_selection: EmbeddedLayerSelection,
    extended_layer_selection: ExtendedLayerSelection,
    operating_point_selection: OperatingPointSelection,
}

impl DecodeOptions {
    /// Default decoder options with unbounded resource limits.
    pub const DEFAULT: Self = Self::new(DecodeLimits::DEFAULT);

    /// Creates decoder options from caller-provided resource limits.
    #[must_use]
    pub const fn new(limits: DecodeLimits) -> Self {
        Self {
            limits,
            output_frame_limit: None,
            y4m_frame_rate_override: None,
            skip_film_grain: false,
            independent_input: false,
            temporal_layer_selection: TemporalLayerSelection::All,
            embedded_layer_selection: EmbeddedLayerSelection::All,
            extended_layer_selection: ExtendedLayerSelection::All,
            operating_point_selection: OperatingPointSelection::None,
        }
    }

    /// Returns the configured resource limits.
    #[must_use]
    pub const fn limits(self) -> DecodeLimits {
        self.limits
    }
    decode_option_accessors! {
        output_frame_limit, with_output_frame_limit, Option<NonZeroU64>, "Returns the optional caller-requested output-frame limit.", "Returns a copy with an optional caller-requested output-frame limit.";
        y4m_frame_rate_override, with_y4m_frame_rate_override, Option<Y4mFrameRate>, "Returns the optional caller-provided Y4M frame-rate override.", "Returns a copy with an optional caller-provided Y4M frame-rate override.";
        skip_film_grain, with_skip_film_grain, bool, "Returns whether output leaves out film grain synthesis.", "Returns a copy that outputs frames with (`false`, the default) or without (`true`) the film grain of AV2 § 7.21.7.";
        independent_input, with_independent_input, bool, "Returns whether the reader can advance independently of output.", "Allows raw and Y4M readers to read ahead while display grain finishes. Enable only if reads never depend on the writer making progress. Defaults to `false`. Byte slices always allow read-ahead.";
        temporal_layer_selection, with_temporal_layer_selection, TemporalLayerSelection, "Returns the caller-requested temporal-layer selection policy.", "Returns a copy with the requested temporal-layer selection policy.";
        embedded_layer_selection, with_embedded_layer_selection, EmbeddedLayerSelection, "Returns the caller-requested embedded-layer selection policy.", "Returns a copy with the requested embedded-layer selection policy.";
        extended_layer_selection, with_extended_layer_selection, ExtendedLayerSelection, "Returns the caller-requested extended-layer selection policy.", "Returns a copy with the requested extended-layer selection policy.";
        operating_point_selection, with_operating_point_selection, OperatingPointSelection, "Returns the caller-requested operating-point selection policy.", "Returns a copy with the requested operating-point selection policy.";
    }
    pub(crate) fn validate_selections(self) -> crate::Result<()> {
        self.temporal_layer_selection.validate()?;
        self.embedded_layer_selection.validate()?;
        self.extended_layer_selection.validate()?;
        self.operating_point_selection.validate_with(
            self.temporal_layer_selection,
            self.embedded_layer_selection,
            self.extended_layer_selection,
        )
    }
}

impl Default for DecodeOptions {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Caller-provided resource limits for decode planning and runtime.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DecodeLimits {
    thresholds: [DecodeLimitThreshold; 15],
}

impl DecodeLimits {
    /// Default unbounded resource policy (callers and fuzzers set explicit caps).
    pub const DEFAULT: Self = Self::all(DecodeLimitThreshold::Unlimited);

    /// Returns an explicit policy with every limit set to zero.
    #[must_use]
    pub const fn zero() -> Self {
        Self::all(DecodeLimitThreshold::Max(0))
    }

    /// Returns an explicit policy with every limit unlimited.
    #[must_use]
    pub const fn unlimited() -> Self {
        Self::all(DecodeLimitThreshold::Unlimited)
    }

    const fn all(threshold: DecodeLimitThreshold) -> Self {
        Self {
            thresholds: [threshold; 15],
        }
    }

    /// Returns the configured threshold for a typed limit name.
    #[must_use]
    pub const fn threshold(self, name: DecodeLimitName) -> DecodeLimitThreshold {
        self.thresholds[name as usize]
    }

    /// Returns a copy with one typed limit threshold replaced.
    #[must_use]
    pub const fn with_limit(
        mut self,
        name: DecodeLimitName,
        threshold: DecodeLimitThreshold,
    ) -> Self {
        self.thresholds[name as usize] = threshold;
        self
    }

    /// Checks an actual value against the configured threshold for a typed limit.
    #[must_use]
    pub const fn check(self, name: DecodeLimitName, actual: u64) -> DecodeLimitCheck {
        DecodeLimitCheck::new(name, self.threshold(name), actual)
    }

    /// Checks an actual value and returns a local error when the limit fails.
    ///
    /// # Errors
    /// Returns [`DecodeLimitError::LimitExceeded`] when `actual` exceeds the configured threshold for `name`.
    pub fn ensure(self, name: DecodeLimitName, actual: u64) -> DecodeLimitResult<DecodeLimitCheck> {
        let check = self.check(name, actual);
        if check.is_allowed() {
            Ok(check)
        } else {
            Err(DecodeLimitError::LimitExceeded { check })
        }
    }

    /// Computes checked multiplication, then compares the product against a typed limit.
    ///
    /// # Errors
    /// Returns [`DecodeLimitError::ArithmeticOverflow`] when `left * right` overflows `u64`, or [`DecodeLimitError::LimitExceeded`] when the product exceeds the configured threshold for `name`.
    pub fn ensure_mul(
        self,
        name: DecodeLimitName,
        left: u64,
        right: u64,
    ) -> DecodeLimitResult<DecodeLimitCheck> {
        let actual = left
            .checked_mul(right)
            .ok_or(DecodeLimitError::ArithmeticOverflow {
                name,
                op: DecodeLimitOp::Mul,
                left,
                right,
            })?;
        self.ensure(name, actual)
    }

    /// Checks a limit and converts the accepted value to a host allocation length.
    ///
    /// # Errors
    /// Returns [`DecodeLimitError::LimitExceeded`] when `actual` exceeds the configured threshold for `name`, or [`DecodeLimitError::HostAllocationTooLarge`] when the accepted value exceeds `MAX_HOST_ALLOCATION_LEN` or does not fit in `usize`.
    pub fn ensure_allocation_len(
        self,
        name: DecodeLimitName,
        actual: u64,
    ) -> DecodeLimitResult<usize> {
        self.ensure(name, actual)?;
        if actual > MAX_HOST_ALLOCATION_LEN {
            return Err(DecodeLimitError::HostAllocationTooLarge { name, actual });
        }
        usize::try_from(actual)
            .map_err(|_| DecodeLimitError::HostAllocationTooLarge { name, actual })
    }
}

impl Default for DecodeLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

decode_limit_table! {
    MaxInputBytes => max_input_bytes, with_max_input_bytes, "max_input_bytes", Bytes, "Maximum accepted input bytes.", "Returns the maximum input byte threshold.", "Returns a copy with the maximum input byte threshold replaced.";
    MaxObus => max_obus, with_max_obus, "max_obus", Count, "Maximum number of traversed OBUs.", "Returns the maximum OBU count threshold.", "Returns a copy with the maximum OBU count threshold replaced.";
    MaxIvfFrameRecords => max_ivf_frame_records, with_max_ivf_frame_records, "max_ivf_frame_records", Count, "Maximum number of traversed IVF frame records.", "Returns the maximum IVF frame-record traversal threshold.", "Returns a copy with the maximum IVF frame-record threshold replaced.";
    MaxFramesToDecode => max_frames_to_decode, with_max_frames_to_decode, "max_frames_to_decode", Count, "Maximum number of frames selected for decode.", "Returns the maximum decoded frame count threshold.", "Returns a copy with the maximum decoded frame count threshold replaced.";
    MaxOutputFrames => max_output_frames, with_max_output_frames, "max_output_frames", Count, "Maximum number of emitted output frames.", "Returns the maximum output frame count threshold.", "Returns a copy with the maximum output frame count threshold replaced.";
    MaxFrameWidth => max_frame_width, with_max_frame_width, "max_frame_width", LumaSamples, "Maximum coded frame width in luma samples.", "Returns the maximum frame width threshold.", "Returns a copy with the maximum frame width threshold replaced.";
    MaxFrameHeight => max_frame_height, with_max_frame_height, "max_frame_height", LumaSamples, "Maximum coded frame height in luma samples.", "Returns the maximum frame height threshold.", "Returns a copy with the maximum frame height threshold replaced.";
    MaxLumaSamplesPerFrame => max_luma_samples_per_frame, with_max_luma_samples_per_frame, "max_luma_samples_per_frame", LumaSamples, "Maximum coded luma samples per frame.", "Returns the maximum luma samples per frame threshold.", "Returns a copy with the maximum luma samples per frame threshold replaced.";
    MaxDecodedFrameBytes => max_decoded_frame_bytes, with_max_decoded_frame_bytes, "max_decoded_frame_bytes", Bytes, "Maximum decoded frame bytes.", "Returns the maximum decoded frame byte threshold.", "Returns a copy with the maximum decoded frame byte threshold replaced.";
    MaxReferenceSlots => max_reference_slots, with_max_reference_slots, "max_reference_slots", Count, "Maximum reference slots.", "Returns the maximum reference slot threshold.", "Returns a copy with the maximum reference slot threshold replaced.";
    MaxReferenceStoreBytes => max_reference_store_bytes, with_max_reference_store_bytes, "max_reference_store_bytes", Bytes, "Peak retained decoded-frame bytes. A finite limit permits one film grain synthesis at a time. Queued and caller-owned display pictures are outside this limit.", "Returns the peak retained decoded-frame byte threshold.", "Returns a copy with the peak retained decoded-frame byte threshold replaced.";
    MaxTileCount => max_tile_count, with_max_tile_count, "max_tile_count", Count, "Maximum tile count.", "Returns the maximum tile count threshold.", "Returns a copy with the maximum tile count threshold replaced.";
    MaxTilePartitionSteps => max_tile_partition_steps, with_max_tile_partition_steps, "max_tile_partition_steps", Count, "Maximum tile partition traversal steps.", "Returns the maximum tile partition traversal step threshold.", "Returns a copy with the maximum tile partition traversal step threshold replaced.";
    MaxTilePayloadBytes => max_tile_payload_bytes, with_max_tile_payload_bytes, "max_tile_payload_bytes", Bytes, "Maximum tile payload bytes.", "Returns the maximum tile payload byte threshold.", "Returns a copy with the maximum tile payload byte threshold replaced.";
    MaxLoopRestorationSourceReads => max_loop_restoration_source_reads, with_max_loop_restoration_source_reads, "max_loop_restoration_source_reads", Count, "Maximum loop-restoration source-read operations.", "Returns the maximum loop-restoration source-read operation threshold.", "Returns a copy with the maximum loop-restoration source-read operation threshold replaced.";
}

impl fmt::Display for DecodeLimitName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Unit used by a decode resource limit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum DecodeLimitUnit {
    /// Bytes.
    Bytes,
    /// Counted items.
    Count,
    /// Luma samples.
    LumaSamples,
}

crate::impl_reason_labels!(pub DecodeLimitUnit {
    Bytes => "bytes",
    Count => "count",
    LumaSamples => "luma_samples",
});

impl fmt::Display for DecodeLimitUnit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Configured threshold for a decode resource limit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum DecodeLimitThreshold {
    /// No finite threshold is configured.
    Unlimited,
    /// Inclusive maximum accepted value.
    Max(u64),
}

impl DecodeLimitThreshold {
    /// Creates an inclusive maximum threshold.
    #[must_use]
    pub const fn max(value: u64) -> Self {
        Self::Max(value)
    }

    /// Creates an unlimited threshold.
    #[must_use]
    pub const fn unlimited() -> Self {
        Self::Unlimited
    }

    /// Returns the configured maximum value, if the threshold is finite.
    #[must_use]
    pub const fn max_value(self) -> Option<u64> {
        match self {
            Self::Unlimited => None,
            Self::Max(value) => Some(value),
        }
    }

    /// Returns true when the actual value is accepted by this threshold.
    #[must_use]
    pub const fn allows(self, actual: u64) -> bool {
        match self {
            Self::Unlimited => true,
            Self::Max(maximum) => actual <= maximum,
        }
    }
}

impl fmt::Display for DecodeLimitThreshold {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unlimited => f.write_str("unlimited"),
            Self::Max(value) => write!(f, "{value}"),
        }
    }
}

/// Checked arithmetic operation used to derive a decode resource value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum DecodeLimitOp {
    /// Checked addition.
    Add,
    /// Checked multiplication.
    Mul,
}

crate::impl_reason_labels!(pub DecodeLimitOp { Add => "add", Mul => "mul" });

impl fmt::Display for DecodeLimitOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Result of a pure decode resource limit check.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DecodeLimitCheck {
    name: DecodeLimitName,
    threshold: DecodeLimitThreshold,
    actual: u64,
    unit: DecodeLimitUnit,
}

impl DecodeLimitCheck {
    #[must_use]
    const fn new(name: DecodeLimitName, threshold: DecodeLimitThreshold, actual: u64) -> Self {
        Self {
            name,
            threshold,
            actual,
            unit: name.unit(),
        }
    }

    /// Returns the checked limit name.
    #[must_use]
    pub const fn name(self) -> DecodeLimitName {
        self.name
    }

    /// Returns the configured threshold.
    #[must_use]
    pub const fn threshold(self) -> DecodeLimitThreshold {
        self.threshold
    }

    /// Returns the measured actual value.
    #[must_use]
    pub const fn actual(self) -> u64 {
        self.actual
    }

    /// Returns the unit for the measured actual value.
    #[must_use]
    pub const fn unit(self) -> DecodeLimitUnit {
        self.unit
    }

    /// Returns true when the check passes the configured threshold.
    #[must_use]
    pub const fn is_allowed(self) -> bool {
        self.threshold.allows(self.actual)
    }
}

/// Typed local failure from a decode resource limit helper.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum DecodeLimitError {
    /// A measured value exceeded its configured threshold.
    #[error("decode limit {} exceeded: actual {} {} is greater than {}", .check.name(), .check.actual(), .check.unit(), .check.threshold())]
    LimitExceeded {
        /// Failed check metadata.
        check: DecodeLimitCheck,
    },
    /// Checked arithmetic overflowed while deriving a measured value.
    #[error("decode limit {name} overflow while deriving value with {op}: {left}, {right}")]
    ArithmeticOverflow {
        /// Limit being derived.
        name: DecodeLimitName,
        /// Checked operation that overflowed.
        op: DecodeLimitOp,
        /// Left operand supplied to the checked operation.
        left: u64,
        /// Right operand supplied to the checked operation.
        right: u64,
    },
    /// An accepted value cannot be represented as a host allocation length.
    #[error("decode limit {name} value {actual} cannot fit in a host allocation length")]
    HostAllocationTooLarge {
        /// Limit being converted to a host allocation length.
        name: DecodeLimitName,
        /// Accepted value that cannot fit in `usize`.
        actual: u64,
    },
}

impl DecodeLimitError {
    /// Returns the failed or derived limit name.
    #[must_use]
    pub const fn name(self) -> DecodeLimitName {
        match self {
            Self::LimitExceeded { check } => check.name(),
            Self::ArithmeticOverflow { name, .. } | Self::HostAllocationTooLarge { name, .. } => {
                name
            }
        }
    }

    /// Returns the failed limit check, if this error came from comparison.
    #[must_use]
    pub const fn check(self) -> Option<DecodeLimitCheck> {
        match self {
            Self::LimitExceeded { check } => Some(check),
            _ => None,
        }
    }

    /// Returns the arithmetic operation, if this error came from arithmetic.
    #[must_use]
    pub const fn op(self) -> Option<DecodeLimitOp> {
        match self {
            Self::ArithmeticOverflow { op, .. } => Some(op),
            _ => None,
        }
    }

    /// Returns the left arithmetic operand, if this error came from arithmetic.
    #[must_use]
    pub const fn left(self) -> Option<u64> {
        match self {
            Self::ArithmeticOverflow { left, .. } => Some(left),
            _ => None,
        }
    }

    /// Returns the right arithmetic operand, if this error came from arithmetic.
    #[must_use]
    pub const fn right(self) -> Option<u64> {
        match self {
            Self::ArithmeticOverflow { right, .. } => Some(right),
            _ => None,
        }
    }

    /// Returns the actual value, if this error carries one.
    #[must_use]
    pub const fn actual(self) -> Option<u64> {
        match self {
            Self::LimitExceeded { check } => Some(check.actual()),
            Self::HostAllocationTooLarge { actual, .. } => Some(actual),
            Self::ArithmeticOverflow { .. } => None,
        }
    }
}

/// Result alias for decode limit helpers.
pub type DecodeLimitResult<T> = Result<T, DecodeLimitError>;

#[cfg(test)]
mod tests;
