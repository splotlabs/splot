// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Error types for reconstruction model construction and kernel validation.

use crate::{BitDepth, PlaneId, PlaneRect, PlaneSize, ReferenceSlot};
use core::fmt;
use thiserror::Error;

/// Result alias used by `splot-recon` constructors and helpers.
pub type Result<T> = core::result::Result<T, ReconError>;

#[inline]
pub(crate) const fn sat_u32(v: usize) -> u32 {
    if v > u32::MAX as usize {
        u32::MAX
    } else {
        v as u32
    }
}
#[inline]
pub(crate) const fn ovf(context: &'static str) -> ReconError {
    ReconError::ArithmeticOverflow { context }
}
#[inline]
pub(crate) const fn len_err(expected: usize, actual: usize) -> ReconError {
    ReconError::BufferLengthMismatch { expected, actual }
}
#[inline]
pub(crate) const fn bounds_err(context: &'static str) -> ReconError {
    ReconError::InvalidBounds { context }
}
#[inline]
pub(crate) const fn param_err(context: &'static str) -> ReconError {
    ReconError::InvalidParameter { context }
}
#[inline]
pub(crate) const fn stride_err(stride_samples: usize, storage_width: usize) -> ReconError {
    ReconError::StrideTooSmall {
        stride_samples,
        storage_width,
    }
}
#[inline]
pub(crate) fn oob(plane: PlaneId, st: PlaneSize, rc: PlaneRect) -> ReconError {
    ReconError::WorkspaceRectOutOfBounds {
        plane,
        storage: st.into(),
        rect: rc.into(),
    }
}
#[inline]
pub(crate) const fn zero_dim(field: &'static str) -> ReconError {
    ReconError::ZeroDimension { field }
}
#[inline]
pub(crate) const fn bad_depth<T: crate::ReconSample>(bit_depth: BitDepth) -> ReconError {
    ReconError::SampleTypeUnsupportedBitDepth {
        sample_type: T::TYPE_NAME,
        bit_depth,
    }
}
#[inline]
pub(crate) const fn alloc_err(plane: PlaneId, context: &'static str) -> ReconError {
    ReconError::WorkspaceAllocationFailed { plane, context }
}

/// Compact `u32`-backed plane size carried in `ReconError` diagnostics.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ErrorSize {
    width: u32,
    height: u32,
}
impl ErrorSize {
    crate::pub_getters! {
        "Converts a `PlaneSize`, saturating dimensions above `u32::MAX`."
        const fn from_size(s: PlaneSize) -> Self => Self { width: sat_u32(s.width()), height: sat_u32(s.height()) };
        "Returns width in samples." const fn width(self) -> u32 => self.width;
        "Returns height in samples." const fn height(self) -> u32 => self.height;
    }
}
impl fmt::Display for ErrorSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}x{}", self.width, self.height)
    }
}
impl From<PlaneSize> for ErrorSize {
    fn from(s: PlaneSize) -> Self {
        Self::from_size(s)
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
    crate::pub_getters! {
        "Converts a `PlaneRect`, saturating coordinates above `u32::MAX`."
        const fn from_rect(r: PlaneRect) -> Self => Self { x: sat_u32(r.x()), y: sat_u32(r.y()), width: sat_u32(r.width()), height: sat_u32(r.height()) };
    }
}
impl fmt::Display for ErrorRect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "x={} y={} width={} height={}",
            self.x, self.y, self.width, self.height
        )
    }
}
impl From<PlaneRect> for ErrorRect {
    fn from(r: PlaneRect) -> Self {
        Self::from_rect(r)
    }
}

macro_rules! recon_errors {
    ($($v:ident ($vd:literal, $($err:tt)+) { $($f:ident: $t:ty => $fd:literal),+ $(,)? }),+ $(,)?) => {
        /// Errors reported while constructing decoded frame models or validating kernel arguments.
        #[derive(Clone, Copy, Eq, PartialEq, Error)]
        #[non_exhaustive]
        pub enum ReconError {
            $(#[doc = $vd] #[error($($err)+)] $v { $(#[doc = $fd] $f: $t),+ }),+
        }
        impl fmt::Debug for ReconError {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(self, f)
            }
        }
    };
}
recon_errors! {
    UnsupportedBitDepthIdc("`bit_depth_idc` is not 0 or 1.", "unsupported AV2 bit_depth_idc {idc}; expected 0 or 1") { idc: u8 => "Unsupported `bit_depth_idc`." },
    UnsupportedChromaFormatIdc("`chroma_format_idc` is not in 0..=3.", "unsupported AV2 chroma_format_idc {idc}; expected 0 through 3") { idc: u8 => "Unsupported `chroma_format_idc`." },
    ZeroDimension("A required dimension is zero.", "{field} must be greater than zero") { field: &'static str => "Zero dimension name." },
    ArithmeticOverflow("An arithmetic result overflowed.", "arithmetic overflow while deriving {context}") { context: &'static str => "Overflow context." },
    StrideTooSmall("Plane stride is smaller than storage width.", "plane stride {stride_samples} samples is smaller than storage width {storage_width}") { stride_samples: usize => "Stride in samples.", storage_width: usize => "Storage width in samples." },
    BufferLengthMismatch("Buffer length differs from expected count.", "plane buffer length mismatch: expected {expected} samples, got {actual}") { expected: usize => "Expected sample count.", actual: usize => "Actual sample count." },
    VisibleRectOutOfBounds("Visible rectangle lies outside storage.", "visible rectangle {rect} is outside storage {storage}") { storage: ErrorSize => "Storage size.", rect: ErrorRect => "Offending rectangle." },
    CropOriginNotAligned("Crop origin is not aligned to subsampling.", "luma crop origin ({x}, {y}) is not aligned to subsampling ({subsampling_x}, {subsampling_y})") { x: usize => "Origin x.", y: usize => "Origin y.", subsampling_x: u8 => "Horizontal subsampling.", subsampling_y: u8 => "Vertical subsampling." },
    MissingChromaPlane("Required chroma plane is absent.", "missing required chroma plane {}", .plane.name()) { plane: PlaneId => "Missing plane." },
    UnexpectedChromaPlane("Chroma plane present for monochrome.", "unexpected chroma plane {} for monochrome output", .plane.name()) { plane: PlaneId => "Unexpected plane." },
    PlaneSizeMismatch("Plane visible size mismatch.", "plane {} visible size mismatch: expected {expected}, got {actual}", .plane.name()) { plane: PlaneId => "Plane.", expected: ErrorSize => "Expected visible size.", actual: ErrorSize => "Actual visible size." },
    PlaneStorageSizeMismatch("Plane storage size mismatch.", "plane {} storage size mismatch: expected {expected}, got {actual}", .plane.name()) { plane: PlaneId => "Plane.", expected: ErrorSize => "Expected storage size.", actual: ErrorSize => "Actual storage size." },
    SampleTypeUnsupportedBitDepth("Sample type cannot represent bit depth.", "sample type {sample_type} cannot represent {}-bit decoded output", .bit_depth.bits()) { sample_type: &'static str => "Sample type name.", bit_depth: BitDepth => "Output bit depth." },
    SampleOutOfRange("Sample value exceeds bit-depth maximum.", "plane {} sample {sample_index} value {value} exceeds maximum {max}", .plane.name()) { plane: PlaneId => "Plane.", sample_index: usize => "Sample index.", value: u16 => "Sample value.", max: u16 => "Maximum sample value." },
    SampleValueUnsupportedStorage("Sample value does not fit storage type.", "sample value {value} cannot be represented by {sample_type}; maximum is {max}") { sample_type: &'static str => "Sample type name.", value: u16 => "Sample value.", max: u16 => "Maximum representable value." },
    WorkspaceAllocationFailed("Workspace plane allocation failed.", "failed to allocate {} {context}", .plane.name()) { plane: PlaneId => "Plane.", context: &'static str => "Allocation context." },
    WorkspaceRectOutOfBounds("Workspace rectangle lies outside storage.", "current-frame workspace {} rectangle {rect} is outside storage {storage}", .plane.name()) { plane: PlaneId => "Plane.", storage: ErrorSize => "Storage size.", rect: ErrorRect => "Offending rectangle." },
    InvalidReferenceStoreCapacity("Reference store capacity out of range.", "reference frame store capacity {capacity} is outside 1..={max_slots}") { capacity: usize => "Requested capacity.", max_slots: usize => "Maximum slots." },
    InvalidReferenceSlotIndex("Reference slot index out of range.", "reference slot index {index} is outside 0..{max_slots}") { index: usize => "Slot index.", max_slots: usize => "Maximum slots." },
    ReferenceSlotOutOfBounds("Reference slot exceeds store capacity.", "reference slot {} is outside store capacity {capacity}", .slot.index()) { slot: ReferenceSlot => "Reference slot.", capacity: usize => "Store capacity." },
    InvalidParameter("Invalid reconstruction parameter.", "invalid reconstruction parameter: {context}") { context: &'static str => "Parameter context." },
    InvalidBounds("Invalid reconstruction bounds.", "invalid reconstruction bounds: {context}") { context: &'static str => "Bounds context." },
}

#[cfg(test)]
#[path = "error_tests.rs"]
mod tests;
