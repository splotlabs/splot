// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Source-backed resource-limit API for decode planning and runtime.

use core::{fmt, num::NonZeroU64};

use splot_recon::Y4mFrameRate;

use crate::{
    EmbeddedLayerSelection, ExtendedLayerSelection, OperatingPointSelection, TemporalLayerSelection,
};

const MAX_HOST_ALLOCATION_LEN: u64 = isize::MAX as u64;

/// Result alias for decode limit helpers.
pub type DecodeLimitResult<T> = Result<T, DecodeLimitError>;

macro_rules! decode_option_accessors {
    ($($field:ident, $with:ident, $ty:ty, $get_doc:literal, $with_doc:literal;)*) => {
        $(
            #[doc = $get_doc] #[must_use] pub const fn $field(self) -> $ty { self.$field }
            #[doc = $with_doc] #[must_use] pub const fn $with(mut self, value: $ty) -> Self { self.$field = value; self }
        )*
    };
}
macro_rules! display_as_str {
    ($($ty:ty),*) => {$(
        impl fmt::Display for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(self.as_str()) }
        }
    )*};
}
macro_rules! decode_limit_table {
    ($($variant:ident => $get:ident, $with:ident, $str:literal, $unit:ident, $vdoc:literal, $gdoc:literal, $wdoc:literal;)*) => {
        /// Stable typed name for a configured decode resource limit.
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        #[non_exhaustive]
        #[repr(u8)]
        pub enum DecodeLimitName { $(#[doc = $vdoc] $variant,)* }
        impl DecodeLimitName {
            /// Stable list of every decode resource limit name.
            pub const ALL: [Self; 15] = [$(Self::$variant),*];
            /// Returns the stable snake_case name used in policy surfaces.
            #[must_use] pub const fn as_str(self) -> &'static str { match self { $(Self::$variant => $str),* } }
            /// Returns the unit for measured values compared against this limit.
            #[must_use] pub const fn unit(self) -> DecodeLimitUnit { match self { $(Self::$variant => DecodeLimitUnit::$unit),* } }
        }
        impl DecodeLimits {
            $(
                #[doc = $gdoc] #[must_use] pub const fn $get(self) -> DecodeLimitThreshold { self.threshold(DecodeLimitName::$variant) }
                #[doc = $wdoc] #[must_use] pub const fn $with(self, threshold: DecodeLimitThreshold) -> Self { self.with_limit(DecodeLimitName::$variant, threshold) }
            )*
        }
    };
}
pub_structs! {
    /// Runtime decoder options supplied by the caller.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct DecodeOptions {
        limits: DecodeLimits, output_frame_limit: Option<NonZeroU64>,
        y4m_frame_rate_override: Option<Y4mFrameRate>, skip_film_grain: bool,
        verify_frame_hashes: bool, independent_input: bool, temporal_layer_selection: TemporalLayerSelection,
        embedded_layer_selection: EmbeddedLayerSelection,
        extended_layer_selection: ExtendedLayerSelection,
        operating_point_selection: OperatingPointSelection,
    }
    /// Caller-provided resource limits for decode planning and runtime.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct DecodeLimits { thresholds: [DecodeLimitThreshold; 15] }
    /// Result of a pure decode resource limit check.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct DecodeLimitCheck {
        name: DecodeLimitName, threshold: DecodeLimitThreshold,
        actual: u64, unit: DecodeLimitUnit,
    }
}
pub_enums! {
    /// Unit used by a decode resource limit.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum DecodeLimitUnit {
        /// Bytes of input or storage.
        Bytes,
        /// A number of items, such as OBUs, frames or tiles.
        Count,
        /// Luma samples, for a width, a height or an area.
        LumaSamples,
    }
    /// Configured threshold for a decode resource limit.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum DecodeLimitThreshold {
        /// No maximum, the default.
        Unlimited,
        /// The largest accepted value, in the unit of the limit.
        Max(u64),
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
    /// Typed local failure from a decode resource limit helper.
    #[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
    #[non_exhaustive]
    #[expect(missing_docs, reason = "each variant's error message describes it")]
    pub enum DecodeLimitError {
        #[error("decode limit {} exceeded: actual {} {} is greater than {}", .check.name(), .check.actual(), .check.unit(), .check.threshold())]
        LimitExceeded { check: DecodeLimitCheck },
        #[error("decode limit {name} overflow while deriving value with {op}: {left}, {right}")]
        ArithmeticOverflow { name: DecodeLimitName, op: DecodeLimitOp, left: u64, right: u64 },
        #[error("decode limit {name} value {actual} cannot fit in a host allocation length")]
        HostAllocationTooLarge { name: DecodeLimitName, actual: u64 },
    }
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
            verify_frame_hashes: false,
            independent_input: false,
            temporal_layer_selection: TemporalLayerSelection::All,
            embedded_layer_selection: EmbeddedLayerSelection::All,
            extended_layer_selection: ExtendedLayerSelection::All,
            operating_point_selection: OperatingPointSelection::None,
        }
    }
    pub_getters! {
        "Returns the configured resource limits." #[must_use] const fn limits(self) -> DecodeLimits => self.limits;
    }
    decode_option_accessors! {
        output_frame_limit, with_output_frame_limit, Option<NonZeroU64>, "Returns the optional output-frame limit.", "Returns a copy with an optional output-frame limit.";
        y4m_frame_rate_override, with_y4m_frame_rate_override, Option<Y4mFrameRate>, "Returns the optional Y4M frame-rate override.", "Returns a copy with an optional Y4M frame-rate override.";
        skip_film_grain, with_skip_film_grain, bool, "Returns whether output leaves out film grain synthesis.", "Returns a copy with film-grain skip toggled (AV2 § 7.21.7).";
        verify_frame_hashes, with_verify_frame_hashes, bool, "Returns whether an output picture that differs from its decoded frame hash is an error.", "Returns a copy with the check of decoded frame hashes toggled (AV2 § 6.16.13).";
        independent_input, with_independent_input, bool, "Returns whether the reader can advance independently of output.", "Returns a copy allowing read-ahead while display grain finishes.";
        temporal_layer_selection, with_temporal_layer_selection, TemporalLayerSelection, "Returns the temporal-layer selection policy.", "Returns a copy with the temporal-layer selection policy.";
        embedded_layer_selection, with_embedded_layer_selection, EmbeddedLayerSelection, "Returns the embedded-layer selection policy.", "Returns a copy with the embedded-layer selection policy.";
        extended_layer_selection, with_extended_layer_selection, ExtendedLayerSelection, "Returns the extended-layer selection policy.", "Returns a copy with the extended-layer selection policy.";
        operating_point_selection, with_operating_point_selection, OperatingPointSelection, "Returns the operating-point selection policy.", "Returns a copy with the operating-point selection policy.";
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
impl DecodeLimits {
    /// Default unbounded resource policy.
    pub const DEFAULT: Self = Self::all(DecodeLimitThreshold::Unlimited);
    const fn all(threshold: DecodeLimitThreshold) -> Self {
        Self {
            thresholds: [threshold; 15],
        }
    }
    pub_getters! {
        "Returns an explicit policy with every limit set to zero." #[must_use] const fn zero() -> Self => Self::all(DecodeLimitThreshold::Max(0));
        "Returns an explicit policy with every limit unlimited." #[must_use] const fn unlimited() -> Self => Self::all(DecodeLimitThreshold::Unlimited);
        "Returns the configured threshold for a typed limit name." #[must_use] const fn threshold(self, name: DecodeLimitName) -> DecodeLimitThreshold => self.thresholds[name as usize];
        "Checks an actual value against the configured threshold for a typed limit." #[must_use] const fn check(self, name: DecodeLimitName, actual: u64) -> DecodeLimitCheck => DecodeLimitCheck::new(name, self.threshold(name), actual);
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
    /// Checks an actual value and returns a local error when the limit fails.
    ///
    /// # Errors
    /// Returns [`DecodeLimitError::LimitExceeded`] when `actual` exceeds the configured threshold.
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
    /// Returns [`DecodeLimitError::ArithmeticOverflow`] or [`DecodeLimitError::LimitExceeded`].
    pub fn ensure_mul(
        self,
        name: DecodeLimitName,
        left: u64,
        right: u64,
    ) -> DecodeLimitResult<DecodeLimitCheck> {
        self.ensure(
            name,
            crate::support::pipeline_limits::checked_mul(name, left, right)?,
        )
    }
    /// Checks a limit and converts the accepted value to a host allocation length.
    ///
    /// # Errors
    /// Returns [`DecodeLimitError::LimitExceeded`] or [`DecodeLimitError::HostAllocationTooLarge`].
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
    MaxInputBytes => max_input_bytes, with_max_input_bytes, "max_input_bytes", Bytes, "Maximum accepted input bytes.", "Returns the maximum input byte threshold.", "Replaces the maximum input byte threshold.";
    MaxObus => max_obus, with_max_obus, "max_obus", Count, "Maximum traversed OBUs.", "Returns the maximum OBU count threshold.", "Replaces the maximum OBU count threshold.";
    MaxIvfFrameRecords => max_ivf_frame_records, with_max_ivf_frame_records, "max_ivf_frame_records", Count, "Maximum traversed IVF frame records.", "Returns the maximum IVF frame-record threshold.", "Replaces the maximum IVF frame-record threshold.";
    MaxFramesToDecode => max_frames_to_decode, with_max_frames_to_decode, "max_frames_to_decode", Count, "Maximum frames selected for decode.", "Returns the maximum decoded frame count threshold.", "Replaces the maximum decoded frame count threshold.";
    MaxOutputFrames => max_output_frames, with_max_output_frames, "max_output_frames", Count, "Maximum emitted output frames.", "Returns the maximum output frame count threshold.", "Replaces the maximum output frame count threshold.";
    MaxFrameWidth => max_frame_width, with_max_frame_width, "max_frame_width", LumaSamples, "Maximum coded frame width in luma samples.", "Returns the maximum frame width threshold.", "Replaces the maximum frame width threshold.";
    MaxFrameHeight => max_frame_height, with_max_frame_height, "max_frame_height", LumaSamples, "Maximum coded frame height in luma samples.", "Returns the maximum frame height threshold.", "Replaces the maximum frame height threshold.";
    MaxLumaSamplesPerFrame => max_luma_samples_per_frame, with_max_luma_samples_per_frame, "max_luma_samples_per_frame", LumaSamples, "Maximum coded luma samples per frame.", "Returns the maximum luma samples per frame threshold.", "Replaces the maximum luma samples per frame threshold.";
    MaxDecodedFrameBytes => max_decoded_frame_bytes, with_max_decoded_frame_bytes, "max_decoded_frame_bytes", Bytes, "Maximum decoded frame bytes.", "Returns the maximum decoded frame byte threshold.", "Replaces the maximum decoded frame byte threshold.";
    MaxReferenceSlots => max_reference_slots, with_max_reference_slots, "max_reference_slots", Count, "Maximum reference slots.", "Returns the maximum reference slot threshold.", "Replaces the maximum reference slot threshold.";
    MaxReferenceStoreBytes => max_reference_store_bytes, with_max_reference_store_bytes, "max_reference_store_bytes", Bytes, "Peak retained decoded-frame bytes.", "Returns the peak retained decoded-frame byte threshold.", "Replaces the peak retained decoded-frame byte threshold.";
    MaxTileCount => max_tile_count, with_max_tile_count, "max_tile_count", Count, "Maximum tile count.", "Returns the maximum tile count threshold.", "Replaces the maximum tile count threshold.";
    MaxTilePartitionSteps => max_tile_partition_steps, with_max_tile_partition_steps, "max_tile_partition_steps", Count, "Maximum tile partition traversal steps.", "Returns the maximum tile partition traversal step threshold.", "Replaces the maximum tile partition traversal step threshold.";
    MaxTilePayloadBytes => max_tile_payload_bytes, with_max_tile_payload_bytes, "max_tile_payload_bytes", Bytes, "Maximum tile payload bytes.", "Returns the maximum tile payload byte threshold.", "Replaces the maximum tile payload byte threshold.";
    MaxLoopRestorationSourceReads => max_loop_restoration_source_reads, with_max_loop_restoration_source_reads, "max_loop_restoration_source_reads", Count, "Maximum loop-restoration source-read operations.", "Returns the maximum loop-restoration source-read threshold.", "Replaces the maximum loop-restoration source-read threshold.";
}
crate::impl_reason_labels!(pub DecodeLimitUnit { Bytes => "bytes", Count => "count", LumaSamples => "luma_samples" });
crate::impl_reason_labels!(pub DecodeLimitOp { Add => "add", Mul => "mul" });
display_as_str!(DecodeLimitName, DecodeLimitUnit, DecodeLimitOp);
impl DecodeLimitThreshold {
    pub_getters! {
        "Creates an inclusive maximum threshold." #[must_use] const fn max(value: u64) -> Self => Self::Max(value);
        "Creates an unlimited threshold." #[must_use] const fn unlimited() -> Self => Self::Unlimited;
        "Returns the configured maximum value, if finite." #[must_use] const fn max_value(self) -> Option<u64> => match self { Self::Unlimited => None, Self::Max(v) => Some(v) };
        "Returns true when `actual` is accepted by this threshold." #[must_use] const fn allows(self, actual: u64) -> bool => match self { Self::Unlimited => true, Self::Max(m) => actual <= m };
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
impl DecodeLimitCheck {
    const fn new(name: DecodeLimitName, threshold: DecodeLimitThreshold, actual: u64) -> Self {
        Self {
            name,
            threshold,
            actual,
            unit: name.unit(),
        }
    }
    pub_getters! {
        "Returns the checked limit name." #[must_use] const fn name(self) -> DecodeLimitName => self.name;
        "Returns the configured threshold." #[must_use] const fn threshold(self) -> DecodeLimitThreshold => self.threshold;
        "Returns the measured actual value." #[must_use] const fn actual(self) -> u64 => self.actual;
        "Returns the unit for the measured actual value." #[must_use] const fn unit(self) -> DecodeLimitUnit => self.unit;
        "Returns true when the check passes the configured threshold." #[must_use] const fn is_allowed(self) -> bool => self.threshold.allows(self.actual);
    }
}
impl DecodeLimitError {
    pub_getters! {
        "Returns the failed or derived limit name." #[must_use] const fn name(self) -> DecodeLimitName => match self { Self::LimitExceeded { check } => check.name(), Self::ArithmeticOverflow { name, .. } | Self::HostAllocationTooLarge { name, .. } => name };
        "Returns the failed limit check, if from comparison." #[must_use] const fn check(self) -> Option<DecodeLimitCheck> => match self { Self::LimitExceeded { check } => Some(check), _ => None };
        "Returns the arithmetic operation, if from arithmetic." #[must_use] const fn op(self) -> Option<DecodeLimitOp> => match self { Self::ArithmeticOverflow { op, .. } => Some(op), _ => None };
        "Returns the left arithmetic operand, if from arithmetic." #[must_use] const fn left(self) -> Option<u64> => match self { Self::ArithmeticOverflow { left, .. } => Some(left), _ => None };
        "Returns the right arithmetic operand, if from arithmetic." #[must_use] const fn right(self) -> Option<u64> => match self { Self::ArithmeticOverflow { right, .. } => Some(right), _ => None };
        "Returns the actual value, if this error carries one." #[must_use] const fn actual(self) -> Option<u64> => match self { Self::LimitExceeded { check } => Some(check.actual()), Self::HostAllocationTooLarge { actual, .. } => Some(actual), Self::ArithmeticOverflow { .. } => None };
    }
}
#[cfg(test)]
mod tests;
