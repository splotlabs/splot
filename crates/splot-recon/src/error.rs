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
#[allow(missing_docs)]
pub enum ReconError {
    #[error("unsupported AV2 bit_depth_idc {idc}; expected 0 or 1")]
    UnsupportedBitDepthIdc { idc: u8 },
    #[error("unsupported AV2 chroma_format_idc {idc}; expected 0 through 3")]
    UnsupportedChromaFormatIdc { idc: u8 },
    #[error("{field} must be greater than zero")]
    ZeroDimension { field: &'static str },
    #[error("arithmetic overflow while deriving {context}")]
    ArithmeticOverflow { context: &'static str },
    #[error("plane stride {stride_samples} samples is smaller than storage width {storage_width}")]
    StrideTooSmall {
        stride_samples: usize,
        storage_width: usize,
    },
    #[error("plane buffer length mismatch: expected {expected} samples, got {actual}")]
    BufferLengthMismatch { expected: usize, actual: usize },
    #[error("visible rectangle {rect} is outside storage {storage}")]
    VisibleRectOutOfBounds { storage: ErrorSize, rect: ErrorRect },
    #[error(
        "luma crop origin ({x}, {y}) is not aligned to subsampling ({subsampling_x}, {subsampling_y})"
    )]
    CropOriginNotAligned {
        x: usize,
        y: usize,
        subsampling_x: u8,
        subsampling_y: u8,
    },
    #[error("missing required chroma plane {}", .plane.name())]
    MissingChromaPlane { plane: PlaneId },
    #[error("unexpected chroma plane {} for monochrome output", .plane.name())]
    UnexpectedChromaPlane { plane: PlaneId },
    #[error("plane {} visible size mismatch: expected {expected}, got {actual}", .plane.name())]
    PlaneSizeMismatch {
        plane: PlaneId,
        expected: ErrorSize,
        actual: ErrorSize,
    },
    #[error("plane {} storage size mismatch: expected {expected}, got {actual}", .plane.name())]
    PlaneStorageSizeMismatch {
        plane: PlaneId,
        expected: ErrorSize,
        actual: ErrorSize,
    },
    #[error("sample type {sample_type} cannot represent {}-bit decoded output", .bit_depth.bits())]
    SampleTypeUnsupportedBitDepth {
        sample_type: &'static str,
        bit_depth: BitDepth,
    },
    #[error("plane {} sample {sample_index} value {value} exceeds maximum {max}", .plane.name())]
    SampleOutOfRange {
        plane: PlaneId,
        sample_index: usize,
        value: u16,
        max: u16,
    },
    #[error("sample value {value} cannot be represented by {sample_type}; maximum is {max}")]
    SampleValueUnsupportedStorage {
        sample_type: &'static str,
        value: u16,
        max: u16,
    },
    #[error("failed to allocate {} {context}", .plane.name())]
    WorkspaceAllocationFailed {
        plane: PlaneId,
        context: &'static str,
    },
    #[error("current-frame workspace {} rectangle {rect} is outside storage {storage}", .plane.name())]
    WorkspaceRectOutOfBounds {
        plane: PlaneId,
        storage: ErrorSize,
        rect: ErrorRect,
    },
    #[error("reference frame store capacity {capacity} is outside 1..={max_slots}")]
    InvalidReferenceStoreCapacity { capacity: usize, max_slots: usize },
    #[error("reference slot index {index} is outside 0..{max_slots}")]
    InvalidReferenceSlotIndex { index: usize, max_slots: usize },
    #[error("reference slot {} is outside store capacity {capacity}", .slot.index())]
    ReferenceSlotOutOfBounds {
        slot: ReferenceSlot,
        capacity: usize,
    },
    #[error("invalid reconstruction parameter: {context}")]
    InvalidParameter { context: &'static str },
    #[error("invalid reconstruction bounds: {context}")]
    InvalidBounds { context: &'static str },
}

#[cfg(test)]
#[path = "error_tests.rs"]
mod tests;
