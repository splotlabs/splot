// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Directional-angle intra prediction primitives.

use splot_core::simd::SimdBackend;

use crate::intra_dc_math::{
    validate_intra_edge_samples, validate_output_shape, validate_sample_type,
};
use crate::{BitDepth, IntraRectBlockSize, ReconError, ReconSample, Result};

#[cfg(test)]
use crate::intra_edge_filter::INTRA_EDGE_KERNEL;
#[cfg(test)]
pub(crate) use crate::intra_edge_filter::apply_intra_edge_filter;
pub use crate::intra_edge_filter::filter_intra_edge_corner;

const ANGLE_D45: u16 = 45;
const ANGLE_D67: u16 = 67;
const ANGLE_D113: u16 = 113;
const ANGLE_D135: u16 = 135;
const ANGLE_D157: u16 = 157;
const ANGLE_D203: u16 = 203;

pub(super) const DR_INTRA_DERIVATIVE: [u16; 90] = [
    0, 4096, 2048, 1365, 1024, 819, 682, 585, 512, 455, 409, 409, 409, 372, 341, 292, 273, 256,
    227, 215, 204, 186, 178, 170, 157, 151, 146, 136, 132, 128, 117, 110, 107, 99, 97, 97, 93, 87,
    83, 81, 77, 74, 73, 69, 66, 64, 62, 59, 56, 55, 53, 50, 49, 47, 44, 42, 42, 41, 38, 37, 35, 32,
    31, 30, 28, 27, 26, 24, 23, 22, 20, 19, 18, 16, 15, 14, 12, 11, 10, 10, 10, 9, 8, 7, 6, 5, 4,
    3, 2, 1,
];

pub(super) const ZONE_1_MAX: u16 = 90;
pub(super) const ZONE_3_MIN: u16 = 180;
pub(super) const ZONE_3_INDEX_BASE: u16 = 270;

const DR_INTERP_FILTER_SHIFTS: usize = 32;
const DR_INTERP_FILTER_TAPS: usize = 4;

#[rustfmt::skip]
const DR_INTERP_FILTER: [[i32; DR_INTERP_FILTER_TAPS]; DR_INTERP_FILTER_SHIFTS] = [
    [0, 128, 0, 0],     [-2, 127, 4, -1],   [-3, 125, 8, -2],
    [-5, 123, 13, -3],  [-6, 121, 17, -4],  [-7, 118, 22, -5],
    [-9, 116, 27, -6],  [-9, 112, 32, -7],  [-10, 109, 37, -8],
    [-11, 106, 41, -8], [-11, 102, 46, -9], [-12, 98, 52, -10],
    [-12, 94, 56, -10], [-12, 90, 61, -11], [-12, 85, 66, -11],
    [-12, 81, 71, -12], [-12, 76, 76, -12], [-12, 71, 81, -12],
    [-11, 66, 85, -12], [-11, 61, 90, -12], [-10, 56, 94, -12],
    [-10, 52, 98, -12], [-9, 46, 102, -11], [-8, 41, 106, -11],
    [-8, 37, 109, -10], [-7, 32, 112, -9],  [-6, 27, 116, -9],
    [-5, 22, 118, -7],  [-4, 17, 121, -6],  [-3, 13, 123, -5],
    [-2, 8, 125, -3],   [-1, 4, 127, -2],
];

/// Supported one-sided directional-angle pAngle.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct IntraDirectionalAngle {
    p_angle: u16,
}

impl IntraDirectionalAngle {
    /// AV2 `D45_PRED`, `Mode_To_Angle == 45`.
    pub const D45: Self = Self { p_angle: ANGLE_D45 };

    /// AV2 `D67_PRED`, `Mode_To_Angle == 67`.
    pub const D67: Self = Self { p_angle: ANGLE_D67 };

    /// AV2 `D203_PRED`, `Mode_To_Angle == 203`.
    pub const D203: Self = Self {
        p_angle: ANGLE_D203,
    };

    /// Creates a supported one-sided directional angle from an AV2 pAngle.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub const fn try_from_p_angle(p_angle: u16) -> Result<Self> {
        if Self::derivative_for(p_angle).is_some() {
            Ok(Self { p_angle })
        } else {
            Err(ReconError::InvalidParameter {
                context: "unsupported one-sided intra directional angle",
            })
        }
    }

    const fn derivative_for(p_angle: u16) -> Option<u16> {
        if p_angle > 0 && p_angle < ZONE_1_MAX {
            return Some(DR_INTRA_DERIVATIVE[p_angle as usize]);
        }
        if p_angle > ZONE_3_MIN && p_angle < ZONE_3_INDEX_BASE {
            let index = (ZONE_3_INDEX_BASE - p_angle) as usize;
            return Some(DR_INTRA_DERIVATIVE[index]);
        }
        None
    }

    /// Returns the AV2 pAngle value.
    pub const fn p_angle(self) -> u16 {
        self.p_angle
    }

    /// Returns whether this angle reads the above row (`pAngle < 90`); otherwise left column.
    pub const fn uses_above_edge(self) -> bool {
        self.p_angle < ZONE_1_MAX
    }

    const fn branch(self) -> DirectionalAngleBranch {
        let derivative = match Self::derivative_for(self.p_angle) {
            Some(derivative) => derivative,
            None => 0,
        };
        if self.p_angle < ZONE_1_MAX {
            DirectionalAngleBranch::Above { derivative }
        } else {
            DirectionalAngleBranch::Left { derivative }
        }
    }
}

/// Caller-provided prepared edge samples for one-sided AV2 §7.13.2.8 prediction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntraDirectionalAngleEdges<'a, T: ReconSample> {
    left: Option<&'a [T]>,
    above: Option<&'a [T]>,
}

impl<'a, T: ReconSample> IntraDirectionalAngleEdges<'a, T> {
    /// Creates a prepared edge set from optional left and above edges.
    pub const fn new(left: Option<&'a [T]>, above: Option<&'a [T]>) -> Self {
        Self { left, above }
    }

    /// Creates an edge set with only `LeftCol[0..w+h)` available.
    pub const fn left(left: &'a [T]) -> Self {
        Self::new(Some(left), None)
    }

    /// Creates an edge set with only `AboveRow[0..w+h)` available.
    pub const fn above(above: &'a [T]) -> Self {
        Self::new(None, Some(above))
    }

    /// Creates an edge set with both left and above samples available.
    pub const fn both(left: &'a [T], above: &'a [T]) -> Self {
        Self::new(Some(left), Some(above))
    }

    /// Returns prepared left edge samples when available.
    pub const fn left_samples(self) -> Option<&'a [T]> {
        self.left
    }

    /// Returns prepared above edge samples when available.
    pub const fn above_samples(self) -> Option<&'a [T]> {
        self.above
    }
}

/// Supported middle directional-angle pAngle.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct IntraMiddleDirectionalAngle {
    p_angle: u16,
}

impl IntraMiddleDirectionalAngle {
    /// AV2 `D113_PRED`, `Mode_To_Angle == 113`.
    pub const D113: Self = Self {
        p_angle: ANGLE_D113,
    };

    /// AV2 `D135_PRED`, `Mode_To_Angle == 135`.
    pub const D135: Self = Self {
        p_angle: ANGLE_D135,
    };

    /// AV2 `D157_PRED`, `Mode_To_Angle == 157`.
    pub const D157: Self = Self {
        p_angle: ANGLE_D157,
    };

    /// Creates a supported middle directional angle from an AV2 pAngle.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub const fn try_from_p_angle(p_angle: u16) -> Result<Self> {
        if p_angle > ZONE_1_MAX && p_angle < ZONE_3_MIN {
            Ok(Self { p_angle })
        } else {
            Err(ReconError::InvalidParameter {
                context: "unsupported middle intra directional angle",
            })
        }
    }

    /// Returns the AV2 pAngle value.
    pub const fn p_angle(self) -> u16 {
        self.p_angle
    }

    fn branch(self) -> MiddleDirectionalAngleBranch {
        let dx = DR_INTRA_DERIVATIVE[usize::from(ZONE_3_MIN - self.p_angle)];
        let dy = DR_INTRA_DERIVATIVE[usize::from(self.p_angle - ZONE_1_MAX)];
        MiddleDirectionalAngleBranch { dx, dy }
    }
}

/// Caller-provided prepared edge samples for middle AV2 §7.13.2.8 prediction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntraMiddleDirectionalAngleEdges<'a, T: ReconSample> {
    left_with_minus_one: Option<&'a [T]>,
    above_with_minus_one: Option<&'a [T]>,
}

impl<'a, T: ReconSample> IntraMiddleDirectionalAngleEdges<'a, T> {
    /// Creates a prepared middle-edge set from optional left and above edges.
    pub const fn new(
        left_with_minus_one: Option<&'a [T]>,
        above_with_minus_one: Option<&'a [T]>,
    ) -> Self {
        Self {
            left_with_minus_one,
            above_with_minus_one,
        }
    }

    /// Creates an edge set with both `LeftCol[-1..h)` and `AboveRow[-1..w)`.
    pub const fn both(left_with_minus_one: &'a [T], above_with_minus_one: &'a [T]) -> Self {
        Self::new(Some(left_with_minus_one), Some(above_with_minus_one))
    }

    /// Returns prepared left edge samples when available.
    pub const fn left_with_minus_one(self) -> Option<&'a [T]> {
        self.left_with_minus_one
    }

    /// Returns prepared above edge samples when available.
    pub const fn above_with_minus_one(self) -> Option<&'a [T]> {
        self.above_with_minus_one
    }
}

/// Caller-provided prepared edge samples for the luma IDIF middle AV2 §7.13.2.8 prediction (`enableIdif == 1`).
pub type IntraMiddleDirectionalAngleIdifEdges<'a, T> =
    IntraMiddleDirectionalAngleIdifMrlEdges<'a, T>;

/// Caller-provided prepared edge samples for luma IDIF middle prediction with AV2 §5.20.5.5 `MrlIndex > 0`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntraMiddleDirectionalAngleIdifMrlEdges<'a, T: ReconSample> {
    left_idif: Option<&'a [T]>,
    above_idif: Option<&'a [T]>,
}

impl<'a, T: ReconSample> IntraMiddleDirectionalAngleIdifMrlEdges<'a, T> {
    /// Creates an MRL middle-edge set from optional left and above edges.
    pub const fn new(left_idif: Option<&'a [T]>, above_idif: Option<&'a [T]>) -> Self {
        Self {
            left_idif,
            above_idif,
        }
    }

    /// Creates an MRL edge set with both left and above edges available.
    pub const fn both(left_idif: &'a [T], above_idif: &'a [T]) -> Self {
        Self::new(Some(left_idif), Some(above_idif))
    }
}

/// Caller-provided prepared edge for the luma IDIF one-sided AV2 §7.13.2.8 prediction: the zone-1 above edge (`pAngle < 90`, step 1) or the symmetric zone-3 left edge (`pAngle > 180`, step 3), both with `enableIdif == 1`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntraDirectionalAngleIdifEdges<'a, T: ReconSample> {
    edge: &'a [T],
    is_above: bool,
}

impl<'a, T: ReconSample> IntraDirectionalAngleIdifEdges<'a, T> {
    /// Creates a zone-1 IDIF above-edge set from the prepared above samples.
    pub const fn above(above_idif: &'a [T]) -> Self {
        Self {
            edge: above_idif,
            is_above: true,
        }
    }

    /// Creates a zone-3 IDIF left-edge set from the prepared left samples.
    pub const fn left(left_idif: &'a [T]) -> Self {
        Self {
            edge: left_idif,
            is_above: false,
        }
    }
}

#[cfg(test)]
pub(crate) fn predict_intra_directional_angle_rect_into<T: ReconSample>(
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    angle: IntraDirectionalAngle,
    edges: IntraDirectionalAngleEdges<'_, T>,
    output: &mut [T],
    stride_samples: usize,
) -> Result<()> {
    predict_intra_directional_angle_rect_into_with(
        crate::test_backend(),
        bit_depth,
        size,
        angle,
        edges,
        output,
        stride_samples,
    )
}

/// Writes a supported one-sided AV2 §7.13.2.8 directional prediction into caller storage using caller-selected `backend`.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
pub fn predict_intra_directional_angle_rect_into_with<T: ReconSample>(
    backend: SimdBackend,
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    angle: IntraDirectionalAngle,
    edges: IntraDirectionalAngleEdges<'_, T>,
    output: &mut [T],
    stride_samples: usize,
) -> Result<()> {
    let edge = validate_inputs(bit_depth, size, angle, edges, output.len(), stride_samples)?;
    write_prediction(
        backend,
        bit_depth,
        size,
        angle,
        edge,
        output,
        stride_samples,
    )
}

#[cfg(test)]
pub(crate) fn predict_intra_middle_directional_angle_rect_into<T: ReconSample>(
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    angle: IntraMiddleDirectionalAngle,
    edges: IntraMiddleDirectionalAngleEdges<'_, T>,
    output: &mut [T],
    stride_samples: usize,
) -> Result<()> {
    predict_intra_middle_directional_angle_rect_into_with(
        crate::test_backend(),
        bit_depth,
        size,
        angle,
        edges,
        output,
        stride_samples,
    )
}

/// Writes a supported middle AV2 §7.13.2.8 directional prediction into caller storage using caller-selected `backend`.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
pub fn predict_intra_middle_directional_angle_rect_into_with<T: ReconSample>(
    backend: SimdBackend,
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    angle: IntraMiddleDirectionalAngle,
    edges: IntraMiddleDirectionalAngleEdges<'_, T>,
    output: &mut [T],
    stride_samples: usize,
) -> Result<()> {
    let [left, above] =
        validate_middle_inputs(bit_depth, size, angle, edges, output.len(), stride_samples)?;
    dispatch_middle(
        backend,
        bit_depth,
        size,
        angle,
        lines::LineFilter::Bilinear,
        0,
        [left, above],
        output,
        stride_samples,
    )
}

/// Writes a supported luma IDIF middle AV2 §7.13.2.8 directional prediction (`enableIdif == 1`) into caller storage using caller-selected `backend`.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
pub fn predict_intra_middle_directional_angle_rect_idif_into_with<T: ReconSample>(
    backend: SimdBackend,
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    angle: IntraMiddleDirectionalAngle,
    edges: IntraMiddleDirectionalAngleIdifEdges<'_, T>,
    output: &mut [T],
    stride_samples: usize,
) -> Result<()> {
    predict_intra_middle_directional_angle_rect_idif_mrl_into_with(
        backend,
        bit_depth,
        size,
        angle,
        edges,
        0,
        output,
        stride_samples,
    )
}

/// Writes a luma IDIF middle directional prediction with AV2 §5.20.5.5 `MrlIndex` using caller-selected `backend`.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
#[expect(clippy::too_many_arguments)]
pub fn predict_intra_middle_directional_angle_rect_idif_mrl_into_with<T: ReconSample>(
    backend: SimdBackend,
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    angle: IntraMiddleDirectionalAngle,
    edges: IntraMiddleDirectionalAngleIdifMrlEdges<'_, T>,
    mrl_index: usize,
    output: &mut [T],
    stride_samples: usize,
) -> Result<()> {
    let [left, above] = validate_middle_idif_mrl_inputs(
        bit_depth,
        size,
        edges,
        mrl_index,
        output.len(),
        stride_samples,
    )?;
    dispatch_middle(
        backend,
        bit_depth,
        size,
        angle,
        lines::LineFilter::Idif,
        mrl_index,
        [left, above],
        output,
        stride_samples,
    )
}

#[cfg(test)]
pub(crate) fn predict_intra_directional_angle_rect_one_sided_idif_into<T: ReconSample>(
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    angle: IntraDirectionalAngle,
    edges: IntraDirectionalAngleIdifEdges<'_, T>,
    output: &mut [T],
    stride_samples: usize,
) -> Result<()> {
    predict_intra_directional_angle_rect_one_sided_idif_into_with(
        crate::test_backend(),
        bit_depth,
        size,
        angle,
        edges,
        output,
        stride_samples,
    )
}

/// Writes a supported luma IDIF one-sided AV2 §7.13.2.8 directional prediction into caller storage using caller-selected `backend`.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
pub fn predict_intra_directional_angle_rect_one_sided_idif_into_with<T: ReconSample>(
    backend: SimdBackend,
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    angle: IntraDirectionalAngle,
    edges: IntraDirectionalAngleIdifEdges<'_, T>,
    output: &mut [T],
    stride_samples: usize,
) -> Result<()> {
    predict_intra_directional_angle_rect_one_sided_idif_mrl_into_with(
        backend,
        bit_depth,
        size,
        angle,
        edges,
        0,
        output,
        stride_samples,
    )
}

#[cfg(test)]
pub(crate) fn predict_intra_directional_angle_rect_one_sided_idif_mrl_into<T: ReconSample>(
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    angle: IntraDirectionalAngle,
    edges: IntraDirectionalAngleIdifEdges<'_, T>,
    mrl_index: usize,
    output: &mut [T],
    stride_samples: usize,
) -> Result<()> {
    predict_intra_directional_angle_rect_one_sided_idif_mrl_into_with(
        crate::test_backend(),
        bit_depth,
        size,
        angle,
        edges,
        mrl_index,
        output,
        stride_samples,
    )
}

/// Writes a supported luma IDIF one-sided directional prediction at a §5.20.5.5 `mrl_index` using caller-selected `backend`.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
#[expect(clippy::too_many_arguments)]
pub fn predict_intra_directional_angle_rect_one_sided_idif_mrl_into_with<T: ReconSample>(
    backend: SimdBackend,
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    angle: IntraDirectionalAngle,
    edges: IntraDirectionalAngleIdifEdges<'_, T>,
    mrl_index: usize,
    output: &mut [T],
    stride_samples: usize,
) -> Result<()> {
    let edge = validate_one_sided_idif_inputs(
        bit_depth,
        size,
        angle,
        edges,
        mrl_index,
        output.len(),
        stride_samples,
    )?;
    write_one_sided_idif_prediction(
        backend,
        bit_depth,
        size,
        angle,
        edge,
        mrl_index,
        (output, stride_samples),
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DirectionalAngleBranch {
    Above { derivative: u16 },
    Left { derivative: u16 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct MiddleDirectionalAngleBranch {
    dx: u16,
    dy: u16,
}

fn validate_common<T: ReconSample>(
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    output_len: usize,
    stride_samples: usize,
) -> Result<()> {
    validate_sample_type::<T>(bit_depth)?;
    validate_output_shape(
        size,
        output_len,
        stride_samples,
        "intra prediction output buffer length",
    )?;
    Ok(())
}

fn validate_inputs<T: ReconSample>(
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    angle: IntraDirectionalAngle,
    edges: IntraDirectionalAngleEdges<'_, T>,
    output_len: usize,
    stride_samples: usize,
) -> Result<&[T]> {
    validate_common::<T>(bit_depth, size, output_len, stride_samples)?;
    let edge = (if angle.uses_above_edge() {
        edges.above
    } else {
        edges.left
    })
    .ok_or(ReconError::InvalidParameter {
        context: "missing directional intra edge",
    })?;
    validate_intra_edge_samples(edge, size.width() + size.height(), bit_depth)?;
    Ok(edge)
}

fn validate_middle_inputs<T: ReconSample>(
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    angle: IntraMiddleDirectionalAngle,
    edges: IntraMiddleDirectionalAngleEdges<'_, T>,
    output_len: usize,
    stride_samples: usize,
) -> Result<[&[T]; 2]> {
    validate_common::<T>(bit_depth, size, output_len, stride_samples)?;
    let missing = |context| ReconError::InvalidParameter { context };
    let left = edges
        .left_with_minus_one
        .ok_or_else(|| missing("missing middle directional intra left edge"))?;
    let above = edges
        .above_with_minus_one
        .ok_or_else(|| missing("missing middle directional intra above edge"))?;
    validate_intra_edge_samples(left, size.height() + 1, bit_depth)?;
    validate_intra_edge_samples(above, size.width() + 1, bit_depth)?;
    validate_middle_index_bounds(size, angle, left.len(), above.len())?;
    Ok([left, above])
}

fn validate_middle_idif_mrl_inputs<T: ReconSample>(
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    edges: IntraMiddleDirectionalAngleIdifMrlEdges<'_, T>,
    mrl_index: usize,
    output_len: usize,
    stride_samples: usize,
) -> Result<[&[T]; 2]> {
    validate_common::<T>(bit_depth, size, output_len, stride_samples)?;
    let missing = |context| ReconError::InvalidParameter { context };
    let left = edges
        .left_idif
        .ok_or_else(|| missing("missing middle directional MRL IDIF left edge"))?;
    let above = edges
        .above_idif
        .ok_or_else(|| missing("missing middle directional MRL IDIF above edge"))?;
    let req = |side: usize, context| {
        side.checked_add(mrl_index)
            .and_then(|v| v.checked_add(4))
            .ok_or(ReconError::ArithmeticOverflow { context })
    };
    validate_intra_edge_samples(
        left,
        req(
            size.height(),
            "middle directional angle MRL IDIF left edge length",
        )?,
        bit_depth,
    )?;
    validate_intra_edge_samples(
        above,
        req(
            size.width(),
            "middle directional angle MRL IDIF above edge length",
        )?,
        bit_depth,
    )?;
    Ok([left, above])
}

fn validate_middle_index_bounds(
    size: IntraRectBlockSize,
    angle: IntraMiddleDirectionalAngle,
    left_len: usize,
    above_len: usize,
) -> Result<()> {
    let branch = angle.branch();
    let (dx, dy) = (i32::from(branch.dx), i32::from(branch.dy));
    let width = size.width() as i32;
    let covered = |low: i32, high: i32, len: usize| {
        logical_edge_offset(low, 1, len)?;
        logical_edge_offset(high + 1, 1, len).map(|_| ())
    };
    for row in 0..size.height() as i32 {
        let first_above = (-(row + 1) * dx) >> 6;
        let left_run = (-1 - first_above).clamp(0, width);
        if left_run < width {
            covered(first_above + left_run, first_above + width - 1, above_len)?;
        }
        if left_run > 0 {
            covered(
                (64 * row - left_run * dy) >> 6,
                (64 * row - dy) >> 6,
                left_len,
            )?;
        }
    }
    Ok(())
}

fn write_prediction<T: ReconSample>(
    backend: SimdBackend,
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    angle: IntraDirectionalAngle,
    edge: &[T],
    output: &mut [T],
    stride_samples: usize,
) -> Result<()> {
    if angle == IntraDirectionalAngle::D45 {
        copy_diagonal(size, &edge[1..], output, stride_samples);
        return Ok(());
    }
    dispatch_one_sided(
        backend,
        bit_depth,
        size,
        angle,
        lines::LineFilter::Bilinear,
        edge,
        0,
        output,
        stride_samples,
    )
}

fn copy_diagonal<T: Copy>(size: IntraRectBlockSize, edge: &[T], output: &mut [T], stride: usize) {
    for (row, window) in output
        .chunks_mut(stride)
        .take(size.height())
        .zip(edge.windows(size.width()))
    {
        row[..size.width()].copy_from_slice(window); // splot-copy-ok: publish the projected D45 edge
    }
}

#[expect(clippy::too_many_arguments)]
fn dispatch_one_sided<T: ReconSample>(
    backend: SimdBackend,
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    angle: IntraDirectionalAngle,
    filter: lines::LineFilter,
    edge: &[T],
    mrl_index: usize,
    output: &mut [T],
    stride_samples: usize,
) -> Result<()> {
    if let (Some(edge), Some(output)) = (T::u8_slice(edge), T::u8_slice_mut(output)) {
        return write_one_sided_lines(
            backend,
            bit_depth,
            size,
            angle,
            filter,
            edge,
            mrl_index,
            (output, stride_samples),
        );
    }
    if let (Some(edge), Some(output)) = (T::u16_slice(edge), T::u16_slice_mut(output)) {
        return write_one_sided_lines(
            backend,
            bit_depth,
            size,
            angle,
            filter,
            edge,
            mrl_index,
            (output, stride_samples),
        );
    }
    Err(unsupported_storage::<T>(bit_depth))
}

#[expect(clippy::too_many_arguments)]
fn write_one_sided_lines<P: lines::LineSample>(
    backend: SimdBackend,
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    angle: IntraDirectionalAngle,
    filter: lines::LineFilter,
    edge: &[P],
    mrl_index: usize,
    (output, stride_samples): (&mut [P], usize),
) -> Result<()> {
    let branch = angle.branch();
    let (DirectionalAngleBranch::Above { derivative }
    | DirectionalAngleBranch::Left { derivative }) = branch;
    let idif = filter == lines::LineFilter::Idif;
    let max_base = if idif {
        one_sided_max_base(size, mrl_index)?
    } else {
        (size.width() + size.height() - 1) as i32
    };
    let last = if idif {
        edge[logical_edge_offset(max_base, 2, edge.len())?]
    } else {
        *edge
            .get(max_base as usize)
            .ok_or(ReconError::ArithmeticOverflow {
                context: "one-sided directional angle maxBase sample",
            })?
    };
    let front = usize::from(!idif);
    let line = |line: usize| {
        let idx = (line + 1 + mrl_index) as i32 * i32::from(derivative);
        let base = idx >> 6;
        let (first, active) = if idif {
            (
                usize::try_from(base + 1).unwrap_or(0),
                usize::try_from(max_base - base + 1).unwrap_or(0),
            )
        } else {
            let first = base as usize;
            (first, (max_base as usize).saturating_sub(first))
        };
        Ok(lines::Line {
            first,
            shift: directional_shift(idx),
            active,
        })
    };
    if lines::is_small_one_sided(size, branch) {
        return lines::write_one_sided_small(
            backend,
            size,
            branch,
            filter,
            (edge, front),
            bit_depth.max_sample(),
            last,
            line,
            output,
            stride_samples,
        );
    }
    let padded = lines::PaddedEdge::new(edge, front, bit_depth.max_sample())?;
    lines::write_one_sided(
        backend,
        size,
        branch,
        filter,
        &padded,
        last,
        line,
        output,
        stride_samples,
    )
}

fn unsupported_storage<T: ReconSample>(bit_depth: BitDepth) -> ReconError {
    ReconError::SampleTypeUnsupportedBitDepth {
        sample_type: T::TYPE_NAME,
        bit_depth,
    }
}

fn validate_one_sided_idif_inputs<T: ReconSample>(
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    angle: IntraDirectionalAngle,
    edges: IntraDirectionalAngleIdifEdges<'_, T>,
    mrl_index: usize,
    output_len: usize,
    stride_samples: usize,
) -> Result<&[T]> {
    validate_common::<T>(bit_depth, size, output_len, stride_samples)?;
    if edges.is_above != angle.uses_above_edge() {
        return Err(ReconError::InvalidParameter {
            context: "mismatched one-sided IDIF directional edge",
        });
    }
    let edge = edges.edge;
    let mrl_ext = mrl_index
        .checked_mul(2)
        .ok_or(ReconError::ArithmeticOverflow {
            context: "one-sided directional angle IDIF edge length",
        })?;
    let edge_len = (size.width() + size.height())
        .checked_add(4)
        .and_then(|v| v.checked_add(mrl_ext))
        .ok_or(ReconError::ArithmeticOverflow {
            context: "one-sided directional angle IDIF edge length",
        })?;
    validate_intra_edge_samples(edge, edge_len, bit_depth)?;
    let max_base = one_sided_max_base(size, mrl_index)?;
    let (scaled, offset) = match angle.branch() {
        DirectionalAngleBranch::Above { .. } => (size.height() - 1, size.width() - 1),
        DirectionalAngleBranch::Left { .. } => (size.width() - 1, size.height() - 1),
    };
    let (DirectionalAngleBranch::Above { derivative }
    | DirectionalAngleBranch::Left { derivative }) = angle.branch();
    scaled
        .checked_add(1)
        .and_then(|v| v.checked_add(mrl_index))
        .and_then(|v| i32::try_from(v).ok())
        .and_then(|v| v.checked_mul(i32::from(derivative)))
        .and_then(|idx| (idx >> 6).checked_add(i32::try_from(offset).ok()?))
        .ok_or(ReconError::ArithmeticOverflow {
            context: "one-sided directional angle projection index",
        })?;
    logical_edge_offset(-1, 2, edge.len())?;
    let last_tap = max_base
        .checked_add(DR_INTERP_FILTER_TAPS as i32 - 2)
        .ok_or(ReconError::ArithmeticOverflow {
            context: "one-sided directional angle IDIF tap index",
        })?;
    logical_edge_offset(last_tap, 2, edge.len())?;
    Ok(edge)
}

fn one_sided_max_base(size: IntraRectBlockSize, mrl_index: usize) -> Result<i32> {
    let max_base = mrl_index
        .checked_mul(2)
        .and_then(|ext| {
            (size.width() + size.height())
                .checked_sub(1)?
                .checked_add(ext)
        })
        .ok_or(ReconError::ArithmeticOverflow {
            context: "one-sided directional angle maxBase",
        })?;
    i32::try_from(max_base).map_err(|_| ReconError::ArithmeticOverflow {
        context: "one-sided directional angle maxBase range",
    })
}

fn write_one_sided_idif_prediction<T: ReconSample>(
    backend: SimdBackend,
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    angle: IntraDirectionalAngle,
    edge: &[T],
    mrl_index: usize,
    (output, stride_samples): (&mut [T], usize),
) -> Result<()> {
    if angle == IntraDirectionalAngle::D45 && lines::diagonal_idif_edge_fits(size, edge.len()) {
        copy_diagonal(size, &edge[3 + mrl_index..], output, stride_samples);
        return Ok(());
    }
    dispatch_one_sided(
        backend,
        bit_depth,
        size,
        angle,
        lines::LineFilter::Idif,
        edge,
        mrl_index,
        output,
        stride_samples,
    )
}

#[expect(clippy::too_many_arguments)]
fn dispatch_middle<T: ReconSample>(
    backend: SimdBackend,
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    angle: IntraMiddleDirectionalAngle,
    filter: lines::LineFilter,
    mrl_index: usize,
    [left, above]: [&[T]; 2],
    output: &mut [T],
    stride_samples: usize,
) -> Result<()> {
    if let (Some(left), Some(above), Some(output)) = (
        T::u8_slice(left),
        T::u8_slice(above),
        T::u8_slice_mut(output),
    ) {
        return write_middle_lines(
            backend,
            bit_depth,
            size,
            angle,
            filter,
            mrl_index,
            [left, above],
            output,
            stride_samples,
        );
    }
    if let (Some(left), Some(above), Some(output)) = (
        T::u16_slice(left),
        T::u16_slice(above),
        T::u16_slice_mut(output),
    ) {
        return write_middle_lines(
            backend,
            bit_depth,
            size,
            angle,
            filter,
            mrl_index,
            [left, above],
            output,
            stride_samples,
        );
    }
    Err(unsupported_storage::<T>(bit_depth))
}

#[expect(clippy::too_many_arguments)]
fn write_middle_lines<P: lines::LineSample>(
    backend: SimdBackend,
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    angle: IntraMiddleDirectionalAngle,
    filter: lines::LineFilter,
    mrl_index: usize,
    [left, above]: [&[P]; 2],
    output: &mut [P],
    stride_samples: usize,
) -> Result<()> {
    let max = bit_depth.max_sample();
    let idif = filter == lines::LineFilter::Idif;
    let edge_front = usize::from(!idif);
    let front = if idif { mrl_index as i32 + 1 } else { 1 };
    if lines::is_small_middle(size) {
        return lines::write_middle_small(
            backend,
            size,
            angle,
            filter,
            mrl_index,
            [left, above],
            (edge_front, front),
            max,
            output,
            stride_samples,
        );
    }
    let (padded_left, padded_above) = (
        lines::PaddedEdge::new(left, edge_front, max)?,
        lines::PaddedEdge::new(above, edge_front, max)?,
    );
    let lasts = if idif {
        [None, None]
    } else {
        let (Some(&left_last), Some(&above_last)) = (left.last(), above.last()) else {
            return Err(ReconError::ArithmeticOverflow {
                context: "middle directional angle empty edge",
            });
        };
        [
            Some((left.len() - 1, left_last)),
            Some((above.len() - 1, above_last)),
        ]
    };
    lines::write_middle(
        backend,
        size,
        angle,
        filter,
        mrl_index,
        [&padded_left, &padded_above],
        [front; 2],
        lasts,
        output,
        stride_samples,
    )
}

fn for_each_middle_left_run(
    left_runs: &[u8],
    dy: i32,
    mrl_index: usize,
    mut write: impl FnMut(usize, usize, usize, i32) -> Result<()>,
) -> Result<()> {
    let columns = usize::from(left_runs.iter().copied().max().unwrap_or(0));
    for column in 0..columns {
        let mut row = 0;
        while row < left_runs.len() {
            let first = row;
            while left_runs
                .get(row)
                .is_some_and(|&run| usize::from(run) > column)
            {
                row += 1;
            }
            if row == first {
                row += 1;
                continue;
            }
            write(
                column,
                first,
                row - first,
                first as i32 * 64 - (column + 1 + mrl_index) as i32 * dy,
            )?;
        }
    }
    Ok(())
}

fn directional_shift(idx: i32) -> u16 {
    ((idx >> 1) & 0x1f) as u16
}

#[inline]
fn logical_edge_offset(logical_index: i32, shift: i32, len: usize) -> Result<usize> {
    let offset = logical_index
        .checked_add(shift)
        .and_then(|v| usize::try_from(v).ok())
        .filter(|&offset| offset < len)
        .ok_or(ReconError::ArithmeticOverflow {
            context: "directional angle logical edge coverage",
        })?;
    Ok(offset)
}

#[path = "intra_directional_lines.rs"]
mod lines;

#[cfg(test)]
#[path = "intra_directional_angle_tests.rs"]
mod tests;
