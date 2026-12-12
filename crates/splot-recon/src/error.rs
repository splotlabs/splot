// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Error types for reconstruction model construction and kernel validation.

use thiserror::Error;

use crate::{BitDepth, PlaneId, PlaneRect, PlaneSize, ReferenceSlot};

/// Result alias used by `splot-recon` constructors and helpers.
pub type Result<T> = core::result::Result<T, ReconError>;

#[inline]
pub(crate) const fn sat_u32(value: usize) -> u32 {
    if value > u32::MAX as usize {
        u32::MAX
    } else {
        value as u32
    }
}

/// Compact `u32`-backed plane size carried in `ReconError` diagnostics.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ErrorSize {
    width: u32,
    height: u32,
}

impl ErrorSize {
    /// Converts a `PlaneSize`, saturating dimensions above `u32::MAX`.
    pub const fn from_size(size: PlaneSize) -> Self {
        Self {
            width: sat_u32(size.width()),
            height: sat_u32(size.height()),
        }
    }

    /// Returns width in samples.
    pub const fn width(self) -> u32 {
        self.width
    }

    /// Returns height in samples.
    pub const fn height(self) -> u32 {
        self.height
    }
}

impl core::fmt::Display for ErrorSize {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}x{}", self.width, self.height)
    }
}

impl From<PlaneSize> for ErrorSize {
    fn from(size: PlaneSize) -> Self {
        Self::from_size(size)
    }
}

/// Compact `u32`-backed plane rectangle carried in `ReconError` diagnostics.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ErrorRect {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

impl ErrorRect {
    /// Converts a `PlaneRect`, saturating coordinates above `u32::MAX`.
    pub const fn from_rect(rect: PlaneRect) -> Self {
        Self {
            x: sat_u32(rect.x()),
            y: sat_u32(rect.y()),
            width: sat_u32(rect.width()),
            height: sat_u32(rect.height()),
        }
    }
}

impl core::fmt::Display for ErrorRect {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "x={} y={} width={} height={}",
            self.x, self.y, self.width, self.height
        )
    }
}

impl From<PlaneRect> for ErrorRect {
    fn from(rect: PlaneRect) -> Self {
        Self::from_rect(rect)
    }
}

/// Errors reported while constructing decoded frame models or validating kernel arguments.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Error)]
#[non_exhaustive]
pub enum ReconError {
    /// The `bit_depth_idc` is not 0 or 1.
    #[error("unsupported AV2 bit_depth_idc {idc}; expected 0 or 1")]
    UnsupportedBitDepthIdc {
        /// The unsupported AV2 `bit_depth_idc`.
        idc: u8,
    },
    /// The `chroma_format_idc` is not in 0..=3.
    #[error("unsupported AV2 chroma_format_idc {idc}; expected 0 through 3")]
    UnsupportedChromaFormatIdc {
        /// The unsupported AV2 `chroma_format_idc`.
        idc: u8,
    },
    /// A required dimension is zero.
    #[error("{field} must be greater than zero")]
    ZeroDimension {
        /// Name of the dimension that is zero.
        field: &'static str,
    },
    /// An arithmetic result overflowed its target type.
    #[error("arithmetic overflow while deriving {context}")]
    ArithmeticOverflow {
        /// What was being derived when the overflow occurred.
        context: &'static str,
    },
    /// A plane stride is smaller than its storage width.
    #[error("plane stride {stride_samples} samples is smaller than storage width {storage_width}")]
    StrideTooSmall {
        /// Plane stride in samples.
        stride_samples: usize,
        /// Storage width in samples.
        storage_width: usize,
    },
    /// A buffer length differs from the expected sample count.
    #[error("plane buffer length mismatch: expected {expected} samples, got {actual}")]
    BufferLengthMismatch {
        /// Expected buffer length in samples.
        expected: usize,
        /// Actual buffer length in samples.
        actual: usize,
    },
    /// A visible rectangle lies outside plane storage.
    #[error("visible rectangle {rect} is outside storage {storage}")]
    VisibleRectOutOfBounds {
        /// Plane storage size.
        storage: ErrorSize,
        /// Offending visible rectangle.
        rect: ErrorRect,
    },
    /// The crop origin is not aligned to the subsampling grid.
    #[error(
        "luma crop origin ({x}, {y}) is not aligned to subsampling ({subsampling_x}, {subsampling_y})"
    )]
    CropOriginNotAligned {
        /// Crop origin x.
        x: usize,
        /// Crop origin y.
        y: usize,
        /// Horizontal subsampling shift.
        subsampling_x: u8,
        /// Vertical subsampling shift.
        subsampling_y: u8,
    },
    /// A required chroma plane is absent.
    #[error("missing required chroma plane {}", .plane.name())]
    MissingChromaPlane {
        /// The missing plane.
        plane: PlaneId,
    },
    /// A chroma plane is present for monochrome output.
    #[error("unexpected chroma plane {} for monochrome output", .plane.name())]
    UnexpectedChromaPlane {
        /// The unexpected plane.
        plane: PlaneId,
    },
    /// A plane visible size differs from the expected size.
    #[error("plane {} visible size mismatch: expected {expected}, got {actual}", .plane.name())]
    PlaneSizeMismatch {
        /// The plane concerned.
        plane: PlaneId,
        /// Expected visible size.
        expected: ErrorSize,
        /// Actual visible size.
        actual: ErrorSize,
    },
    /// A plane storage size differs from the expected size.
    #[error("plane {} storage size mismatch: expected {expected}, got {actual}", .plane.name())]
    PlaneStorageSizeMismatch {
        /// The plane concerned.
        plane: PlaneId,
        /// Expected storage size.
        expected: ErrorSize,
        /// Actual storage size.
        actual: ErrorSize,
    },
    /// The sample type cannot represent the output bit depth.
    #[error("sample type {sample_type} cannot represent {}-bit decoded output", .bit_depth.bits())]
    SampleTypeUnsupportedBitDepth {
        /// Name of the sample type.
        sample_type: &'static str,
        /// Output bit depth.
        bit_depth: BitDepth,
    },
    /// A sample value exceeds the maximum for its bit depth.
    #[error("plane {} sample {sample_index} value {value} exceeds maximum {max}", .plane.name())]
    SampleOutOfRange {
        /// The plane concerned.
        plane: PlaneId,
        /// Index of the out-of-range sample.
        sample_index: usize,
        /// The out-of-range sample value.
        value: u16,
        /// Maximum representable sample value.
        max: u16,
    },
    /// A sample value does not fit the sample storage type.
    #[error("sample value {value} cannot be represented by {sample_type}; maximum is {max}")]
    SampleValueUnsupportedStorage {
        /// Name of the sample type.
        sample_type: &'static str,
        /// The sample value.
        value: u16,
        /// Maximum representable sample value.
        max: u16,
    },
    /// A workspace plane allocation failed.
    #[error("failed to allocate {} {context}", .plane.name())]
    WorkspaceAllocationFailed {
        /// The plane concerned.
        plane: PlaneId,
        /// What was being allocated.
        context: &'static str,
    },
    /// A workspace rectangle lies outside plane storage.
    #[error("current-frame workspace {} rectangle {rect} is outside storage {storage}", .plane.name())]
    WorkspaceRectOutOfBounds {
        /// The plane concerned.
        plane: PlaneId,
        /// Plane storage size.
        storage: ErrorSize,
        /// Offending rectangle.
        rect: ErrorRect,
    },
    /// A reference store capacity is outside its valid range.
    #[error("reference frame store capacity {capacity} is outside 1..={max_slots}")]
    InvalidReferenceStoreCapacity {
        /// Requested store capacity.
        capacity: usize,
        /// Maximum reference slots.
        max_slots: usize,
    },
    /// A reference slot index is outside the store.
    #[error("reference slot index {index} is outside 0..{max_slots}")]
    InvalidReferenceSlotIndex {
        /// Reference slot index.
        index: usize,
        /// Maximum reference slots.
        max_slots: usize,
    },
    /// A reference slot lies outside the store capacity.
    #[error("reference slot {} is outside store capacity {capacity}", .slot.index())]
    ReferenceSlotOutOfBounds {
        /// The reference slot concerned.
        slot: ReferenceSlot,
        /// Store capacity.
        capacity: usize,
    },
    /// A reconstruction parameter is invalid.
    #[error("invalid reconstruction parameter: {context}")]
    InvalidParameter {
        /// Static context string for the failure.
        context: &'static str,
    },
    /// Reconstruction bounds are invalid.
    #[error("invalid reconstruction bounds: {context}")]
    InvalidBounds {
        /// Static context string for the failure.
        context: &'static str,
    },
}

#[cfg(test)]
#[path = "error_tests.rs"]
mod tests;
