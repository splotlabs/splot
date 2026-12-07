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

/// Compact `u32`-backed plane size carried in [`ReconError`] diagnostics.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ErrorSize {
    width: u32,
    height: u32,
}

impl ErrorSize {
    /// Converts a [`PlaneSize`], saturating dimensions above `u32::MAX`.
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

/// Compact `u32`-backed plane rectangle carried in [`ReconError`] diagnostics.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ErrorRect {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

impl ErrorRect {
    /// Converts a [`PlaneRect`], saturating coordinates above `u32::MAX`.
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
    /// AV2 § 6.4.1 reserved or unsupported `bit_depth_idc` value.
    #[error("unsupported AV2 bit_depth_idc {idc}; expected 0 or 1")]
    UnsupportedBitDepthIdc {
        /// The rejected `bit_depth_idc` value.
        idc: u8,
    },
    /// AV2 § 6.4.1 reserved or unsupported `chroma_format_idc` value.
    #[error("unsupported AV2 chroma_format_idc {idc}; expected 0 through 3")]
    UnsupportedChromaFormatIdc {
        /// The rejected `chroma_format_idc` value.
        idc: u8,
    },
    /// A dimension that must be positive was zero.
    #[error("{field} must be greater than zero")]
    ZeroDimension {
        /// Name of the zero-valued field.
        field: &'static str,
    },
    /// Checked arithmetic overflowed while deriving a model value.
    #[error("arithmetic overflow while deriving {context}")]
    ArithmeticOverflow {
        /// Short description of the overflowed derivation.
        context: &'static str,
    },
    /// A plane stride was smaller than the storage width.
    #[error("plane stride {stride_samples} samples is smaller than storage width {storage_width}")]
    StrideTooSmall {
        /// Supplied stride in samples.
        stride_samples: usize,
        /// Required minimum stride in samples.
        storage_width: usize,
    },
    /// The supplied backing buffer length did not match the derived length.
    #[error("plane buffer length mismatch: expected {expected} samples, got {actual}")]
    BufferLengthMismatch {
        /// Expected sample count.
        expected: usize,
        /// Actual sample count.
        actual: usize,
    },
    /// A visible rectangle fell outside the storage rectangle.
    #[error("visible rectangle {rect} is outside storage {storage}")]
    VisibleRectOutOfBounds {
        /// Storage dimensions used for the bounds check.
        storage: ErrorSize,
        /// Visible rectangle that exceeded `storage`.
        rect: ErrorRect,
    },
    /// A luma crop origin was not aligned for the chroma subsampling format.
    #[error(
        "luma crop origin ({x}, {y}) is not aligned to subsampling ({subsampling_x}, {subsampling_y})"
    )]
    CropOriginNotAligned {
        /// Luma crop x origin in samples.
        x: usize,
        /// Luma crop y origin in samples.
        y: usize,
        /// AV2 `SubsamplingX` value for the pixel format.
        subsampling_x: u8,
        /// AV2 `SubsamplingY` value for the pixel format.
        subsampling_y: u8,
    },
    /// A non-monochrome decoded frame or workspace was missing a chroma plane.
    #[error("missing required chroma plane {}", .plane.name())]
    MissingChromaPlane {
        /// Missing chroma plane.
        plane: PlaneId,
    },
    /// A monochrome decoded frame unexpectedly included a chroma plane.
    #[error("unexpected chroma plane {} for monochrome output", .plane.name())]
    UnexpectedChromaPlane {
        /// Unexpected chroma plane.
        plane: PlaneId,
    },
    /// A plane's visible size did not match the expected decoded-frame size.
    #[error("plane {} visible size mismatch: expected {expected}, got {actual}", .plane.name())]
    PlaneSizeMismatch {
        /// Plane whose visible size was checked.
        plane: PlaneId,
        /// Expected visible size.
        expected: ErrorSize,
        /// Actual visible size.
        actual: ErrorSize,
    },
    /// A plane's storage size does not match the decoded-frame metadata.
    #[error("plane {} storage size mismatch: expected {expected}, got {actual}", .plane.name())]
    PlaneStorageSizeMismatch {
        /// Plane whose storage size was checked.
        plane: PlaneId,
        /// Expected storage size.
        expected: ErrorSize,
        /// Actual storage size.
        actual: ErrorSize,
    },
    /// The sample storage type cannot represent the requested bit depth.
    #[error("sample type {sample_type} cannot represent {}-bit decoded output", .bit_depth.bits())]
    SampleTypeUnsupportedBitDepth {
        /// Rust sample storage type name.
        sample_type: &'static str,
        /// Requested decoded-frame bit depth.
        bit_depth: BitDepth,
    },
    /// A stored sample exceeded the active decoded-frame bit depth range.
    #[error("plane {} sample {sample_index} value {value} exceeds maximum {max}", .plane.name())]
    SampleOutOfRange {
        /// Plane containing the out-of-range sample.
        plane: PlaneId,
        /// Zero-based index within the plane or slice buffer.
        sample_index: usize,
        /// Observed sample value.
        value: u16,
        /// Maximum sample value allowed by the active bit depth.
        max: u16,
    },
    /// A decoded sample value cannot be represented by the requested storage type.
    #[error("sample value {value} cannot be represented by {sample_type}; maximum is {max}")]
    SampleValueUnsupportedStorage {
        /// Rust sample storage type name.
        sample_type: &'static str,
        /// Observed sample value.
        value: u16,
        /// Maximum value representable by the storage type.
        max: u16,
    },
    /// A workspace or reconstruction scratch allocation failed.
    #[error("failed to allocate {} {context}", .plane.name())]
    WorkspaceAllocationFailed {
        /// Plane whose storage was being allocated.
        plane: PlaneId,
        /// Short description of the failed allocation.
        context: &'static str,
    },
    /// A current-frame workspace rectangle fell outside plane storage.
    #[error("current-frame workspace {} rectangle {rect} is outside storage {storage}", .plane.name())]
    WorkspaceRectOutOfBounds {
        /// Plane whose storage bounds were checked.
        plane: PlaneId,
        /// Storage dimensions used for the bounds check.
        storage: ErrorSize,
        /// Rectangle that exceeded `storage`.
        rect: ErrorRect,
    },
    /// A reference frame store capacity was outside the supported slot range.
    #[error("reference frame store capacity {capacity} is outside 1..={max_slots}")]
    InvalidReferenceStoreCapacity {
        /// Requested store capacity.
        capacity: usize,
        /// Maximum supported store capacity.
        max_slots: usize,
    },
    /// A reference slot index was outside the source-backed slot ceiling.
    #[error("reference slot index {index} is outside 0..{max_slots}")]
    InvalidReferenceSlotIndex {
        /// Requested reference slot index.
        index: usize,
        /// Maximum supported slot count.
        max_slots: usize,
    },
    /// A valid reference slot was outside a particular store's capacity.
    #[error("reference slot {} is outside store capacity {capacity}", .slot.index())]
    ReferenceSlotOutOfBounds {
        /// Requested reference slot.
        slot: ReferenceSlot,
        /// Store capacity used for the bounds check.
        capacity: usize,
    },
    /// A reconstruction kernel parameter was outside its supported AV2 domain.
    #[error("invalid reconstruction parameter: {context}")]
    InvalidParameter {
        /// Short description of the rejected parameter.
        context: &'static str,
    },
    /// A reconstruction region, clip box, or row band was invalid or out of bounds.
    #[error("invalid reconstruction bounds: {context}")]
    InvalidBounds {
        /// Short description of the rejected bounds.
        context: &'static str,
    },
}

#[cfg(test)]
#[path = "error_tests.rs"]
mod tests;
