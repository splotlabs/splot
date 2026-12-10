// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.13.3.18 block inter prediction (sub-pel motion compensation) kernel.

use crate::error::{ReconError, Result};
use crate::format::{BitDepth, ReconSample};
use crate::views::PlaneSlice;
use splot_core::simd::SimdBackend;

#[cfg_attr(not(target_arch = "aarch64"), allow(unused_macros))]
macro_rules! unroll {
    ($row:ident < $rows:expr, [$($n:literal)*] => $body:block) => {
        $(
            if $n < $rows {
                let $row: usize = $n;
                $body
            }
        )*
    };
}

mod block;
mod cell;
mod eight_bit;
mod fullpel_u8;
#[cfg(any(test, feature = "test-oracle"))]
pub(crate) mod oracle;
mod portable;
mod refinemv_window;
mod route;
#[cfg_attr(
    not(target_arch = "aarch64"),
    allow(
        dead_code,
        reason = "walked by the NEON kernels; AVX2 has its own rows"
    )
)]
mod rows;
mod search_window;
mod sixteen_bit;
mod tip_overlap;
use block::Sink;
#[cfg(test)]
pub(crate) use cell::subpel_compound_cells;
pub use cell::{CompoundCells, subpel_compound_cells_with};
pub use fullpel_u8::{UnscaledPut, subpel_compound_block_with, subpel_put_block_with};
#[cfg(feature = "test-oracle")]
pub use refinemv_window::refinemv_fixture_paths;
#[cfg(test)]
pub(crate) use refinemv_window::refinemv_search_windows;
pub use refinemv_window::{REFINEMV_SEARCH_AREA, refinemv_search_windows_with};
use route::ObserveRoute;
#[cfg(feature = "test-oracle")]
pub use route::probe::{
    SubpelRoute, subpel_compound_block_route_with, subpel_compound_cells_route_with,
    subpel_predict_bilinear_u8_route_with, subpel_predict_block_compound_average_route_with,
    subpel_predict_block_compound_intermediate_route_with,
    subpel_predict_block_compound_pair_route_with, subpel_predict_block_strided_route_with,
    subpel_put_block_route_with,
};
#[cfg(all(feature = "test-oracle", target_arch = "aarch64"))]
pub use route::probe::{
    subpel_predict_block_strided_capped_route_with, subpel_predict_block_strided_capped_with,
};
pub use search_window::{
    REFINEMV_NEIGHBORS, refinemv_area_sad_u8_with, subpel_predict_bilinear_u8_with,
};
pub use tip_overlap::{
    BilinearOverlapCarry, bilinear_blend_rows, subpel_predict_12x12_bilinear_overlap_into_with,
};
#[cfg(feature = "test-oracle")]
pub use tip_overlap::{
    tip_carry_fixture_state, tip_overlap_fixture_paths, tip_row_blend_fixture_path,
};

const SCALE_SUBPEL_BITS: u32 = 10;
const MIN_SCALE_STEP: i32 = 1 << (SCALE_SUBPEL_BITS - 4);
const MAX_SCALE_STEP: i32 = 1 << (SCALE_SUBPEL_BITS + 1);
const SUBPEL_BITS: u32 = 4;
const SUBPEL_MASK: i32 = (1 << SUBPEL_BITS) - 1;
const INTER_ROUND0: u32 = 3;
const INTER_ROUND1_NON_COMPOUND: u32 = 11;
const INTER_ROUND1_COMPOUND: u32 = 7;
const EIGHTTAP: u8 = 0;
const EIGHTTAP_SMOOTH: u8 = 1;
const EIGHTTAP_SHARP: u8 = 2;
const BILINEAR: u8 = 3;
const SMALL_BLOCK_EIGHTTAP: u8 = 4;
const SMALL_BLOCK_EIGHTTAP_SMOOTH: u8 = 5;
const NUM_TAPS: usize = 8;
const NUM_PHASES: usize = 16;
const NUM_FILTER_TYPES: usize = 6;
const SMALL_BLOCK_DIM: u32 = 4;

/// AV2 § 7.13.3.18 `Subpel_Filters6`8` interpolation-filter coefficients.
pub const SUBPEL_FILTERS: [[[i32; NUM_TAPS]; NUM_PHASES]; NUM_FILTER_TYPES] = [
    [
        [0, 0, 0, 128, 0, 0, 0, 0],
        [0, 2, -6, 126, 8, -2, 0, 0],
        [0, 2, -10, 122, 18, -4, 0, 0],
        [0, 2, -12, 116, 28, -8, 2, 0],
        [0, 2, -14, 110, 38, -10, 2, 0],
        [0, 2, -14, 102, 48, -12, 2, 0],
        [0, 2, -16, 94, 58, -12, 2, 0],
        [0, 2, -14, 84, 66, -12, 2, 0],
        [0, 2, -14, 76, 76, -14, 2, 0],
        [0, 2, -12, 66, 84, -14, 2, 0],
        [0, 2, -12, 58, 94, -16, 2, 0],
        [0, 2, -12, 48, 102, -14, 2, 0],
        [0, 2, -10, 38, 110, -14, 2, 0],
        [0, 2, -8, 28, 116, -12, 2, 0],
        [0, 0, -4, 18, 122, -10, 2, 0],
        [0, 0, -2, 8, 126, -6, 2, 0],
    ],
    [
        [0, 0, 0, 128, 0, 0, 0, 0],
        [0, 2, 28, 62, 34, 2, 0, 0],
        [0, 0, 26, 62, 36, 4, 0, 0],
        [0, 0, 22, 62, 40, 4, 0, 0],
        [0, 0, 20, 60, 42, 6, 0, 0],
        [0, 0, 18, 58, 44, 8, 0, 0],
        [0, 0, 16, 56, 46, 10, 0, 0],
        [0, -2, 16, 54, 48, 12, 0, 0],
        [0, -2, 14, 52, 52, 14, -2, 0],
        [0, 0, 12, 48, 54, 16, -2, 0],
        [0, 0, 10, 46, 56, 16, 0, 0],
        [0, 0, 8, 44, 58, 18, 0, 0],
        [0, 0, 6, 42, 60, 20, 0, 0],
        [0, 0, 4, 40, 62, 22, 0, 0],
        [0, 0, 4, 36, 62, 26, 0, 0],
        [0, 0, 2, 34, 62, 28, 2, 0],
    ],
    [
        [0, 0, 0, 128, 0, 0, 0, 0],
        [-2, 2, -6, 126, 8, -2, 2, 0],
        [-2, 6, -12, 124, 16, -6, 4, -2],
        [-2, 8, -18, 120, 26, -10, 6, -2],
        [-4, 10, -22, 116, 38, -14, 6, -2],
        [-4, 10, -22, 108, 48, -18, 8, -2],
        [-4, 10, -24, 100, 60, -20, 8, -2],
        [-4, 10, -24, 90, 70, -22, 10, -2],
        [-4, 12, -24, 80, 80, -24, 12, -4],
        [-2, 10, -22, 70, 90, -24, 10, -4],
        [-2, 8, -20, 60, 100, -24, 10, -4],
        [-2, 8, -18, 48, 108, -22, 10, -4],
        [-2, 6, -14, 38, 116, -22, 10, -4],
        [-2, 6, -10, 26, 120, -18, 8, -2],
        [-2, 4, -6, 16, 124, -12, 6, -2],
        [0, 2, -2, 8, 126, -6, 2, -2],
    ],
    [
        [0, 0, 0, 128, 0, 0, 0, 0],
        [0, 0, 0, 120, 8, 0, 0, 0],
        [0, 0, 0, 112, 16, 0, 0, 0],
        [0, 0, 0, 104, 24, 0, 0, 0],
        [0, 0, 0, 96, 32, 0, 0, 0],
        [0, 0, 0, 88, 40, 0, 0, 0],
        [0, 0, 0, 80, 48, 0, 0, 0],
        [0, 0, 0, 72, 56, 0, 0, 0],
        [0, 0, 0, 64, 64, 0, 0, 0],
        [0, 0, 0, 56, 72, 0, 0, 0],
        [0, 0, 0, 48, 80, 0, 0, 0],
        [0, 0, 0, 40, 88, 0, 0, 0],
        [0, 0, 0, 32, 96, 0, 0, 0],
        [0, 0, 0, 24, 104, 0, 0, 0],
        [0, 0, 0, 16, 112, 0, 0, 0],
        [0, 0, 0, 8, 120, 0, 0, 0],
    ],
    [
        [0, 0, 0, 128, 0, 0, 0, 0],
        [0, 0, -4, 126, 8, -2, 0, 0],
        [0, 0, -8, 122, 18, -4, 0, 0],
        [0, 0, -10, 116, 28, -6, 0, 0],
        [0, 0, -12, 110, 38, -8, 0, 0],
        [0, 0, -12, 102, 48, -10, 0, 0],
        [0, 0, -14, 94, 58, -10, 0, 0],
        [0, 0, -12, 84, 66, -10, 0, 0],
        [0, 0, -12, 76, 76, -12, 0, 0],
        [0, 0, -10, 66, 84, -12, 0, 0],
        [0, 0, -10, 58, 94, -14, 0, 0],
        [0, 0, -10, 48, 102, -12, 0, 0],
        [0, 0, -8, 38, 110, -12, 0, 0],
        [0, 0, -6, 28, 116, -10, 0, 0],
        [0, 0, -4, 18, 122, -8, 0, 0],
        [0, 0, -2, 8, 126, -4, 0, 0],
    ],
    [
        [0, 0, 0, 128, 0, 0, 0, 0],
        [0, 0, 30, 62, 34, 2, 0, 0],
        [0, 0, 26, 62, 36, 4, 0, 0],
        [0, 0, 22, 62, 40, 4, 0, 0],
        [0, 0, 20, 60, 42, 6, 0, 0],
        [0, 0, 18, 58, 44, 8, 0, 0],
        [0, 0, 16, 56, 46, 10, 0, 0],
        [0, 0, 14, 54, 48, 12, 0, 0],
        [0, 0, 12, 52, 52, 12, 0, 0],
        [0, 0, 12, 48, 54, 14, 0, 0],
        [0, 0, 10, 46, 56, 16, 0, 0],
        [0, 0, 8, 44, 58, 18, 0, 0],
        [0, 0, 6, 42, 60, 20, 0, 0],
        [0, 0, 4, 40, 62, 22, 0, 0],
        [0, 0, 4, 36, 62, 26, 0, 0],
        [0, 0, 2, 34, 62, 30, 0, 0],
    ],
];

/// AV2 § 6 interpolation filter for inter prediction (`interp_filter`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum InterpolationFilter {
    /// `EIGHTTAP` (`interp_filter == 0`).
    EightTap,
    /// `EIGHTTAP_SMOOTH` (`interp_filter == 1`).
    EightTapSmooth,
    /// `EIGHTTAP_SHARP` (`interp_filter == 2`).
    EightTapSharp,
    /// `BILINEAR` (`interp_filter == 3`).
    Bilinear,
}

impl InterpolationFilter {
    const fn base_index(self) -> u8 {
        match self {
            Self::EightTap => EIGHTTAP,
            Self::EightTapSmooth => EIGHTTAP_SMOOTH,
            Self::EightTapSharp => EIGHTTAP_SHARP,
            Self::Bilinear => BILINEAR,
        }
    }

    const fn pass_index(self, dim: u32) -> u8 {
        if dim <= SMALL_BLOCK_DIM {
            match self {
                Self::EightTap | Self::EightTapSharp => SMALL_BLOCK_EIGHTTAP,
                Self::EightTapSmooth => SMALL_BLOCK_EIGHTTAP_SMOOTH,
                Self::Bilinear => BILINEAR,
            }
        } else {
            self.base_index()
        }
    }
}

/// AV2 § 7.13.3.18 block inter prediction parameters.
#[derive(Clone, Copy, Debug)]
pub struct SubpelPredictParams {
    /// Interpolation filter.
    pub interp: InterpolationFilter,
    /// Block width (`1..=256`).
    pub w: usize,
    /// Block height (`1..=256`).
    pub h: usize,
    /// Horizontal start in 1/1024-sample units.
    pub start_x: i32,
    /// Vertical start in 1/1024-sample units.
    pub start_y: i32,
    /// Horizontal step in 1/1024-sample units.
    pub step_x: i32,
    /// Vertical step in 1/1024-sample units.
    pub step_y: i32,
    /// Left reference clip bound.
    pub first_x: i32,
    /// Top reference clip bound.
    pub first_y: i32,
    /// Right reference clip bound.
    pub last_x: i32,
    /// Bottom reference clip bound.
    pub last_y: i32,
    /// Active bit depth for final `Clip1`.
    pub bit_depth: BitDepth,
}

impl SubpelPredictParams {
    const fn bounds(&self) -> [i32; 4] {
        [self.first_x, self.first_y, self.last_x, self.last_y]
    }
}

/// An unscaled block's § 7.13.3.18 1/1024-sample start `x, y` and clip bounds `firstX, firstY, lastX, lastY`.
pub type CellPlacement = ([i32; 2], [i32; 4]);

const MAX_BLOCK_DIM: usize = 256;

#[cfg(test)]
pub(crate) fn subpel_predict_block<T: ReconSample>(
    reference: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
) -> Result<Vec<u16>> {
    validate_subpel_params(params)?;
    let mut output = vec![0; params.w * params.h];
    subpel_predict_block_strided_into(reference, params, &mut output, params.w)?;
    Ok(output)
}

#[cfg(test)]
pub(crate) fn subpel_predict_block_into<T: ReconSample>(
    reference: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
    output: &mut [u16],
) -> Result<()> {
    subpel_predict_block_strided_into(reference, params, output, params.w)
}

/// Writes one single-reference prediction into contiguous `u16` storage using `backend`.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
pub fn subpel_predict_block_into_with<T: ReconSample>(
    backend: SimdBackend,
    reference: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
    output: &mut [u16],
) -> Result<()> {
    subpel_predict_block_strided_into_with(backend, reference, params, output, params.w)
}

#[cfg(test)]
pub(crate) fn subpel_predict_block_strided_into<T: ReconSample, O: ReconSample>(
    reference: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
    output: &mut [O],
    output_stride: usize,
) -> Result<()> {
    subpel_predict_block_strided_into_with(
        crate::test_backend(),
        reference,
        params,
        output,
        output_stride,
    )
}

/// Writes one single-reference prediction into row-strided `O` storage using `backend`.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
#[inline]
pub fn subpel_predict_block_strided_into_with<T: ReconSample, O: ReconSample>(
    backend: SimdBackend,
    reference: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
    output: &mut [O],
    output_stride: usize,
) -> Result<()> {
    predict_strided(backend, reference, params, output, output_stride, &mut ())
}

#[inline]
fn predict_strided<T: ReconSample, O: ReconSample>(
    backend: SimdBackend,
    reference: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
    output: &mut [O],
    output_stride: usize,
    observer: &mut impl ObserveRoute,
) -> Result<()> {
    let (w, h) = (params.w, params.h);
    if let (Some(src), Some(out)) = (
        T::u8_slice(reference.samples()),
        O::u8_slice_mut(&mut *output),
    ) && params.bit_depth == BitDepth::Eight
        && (params.step_x, params.step_y) == (1 << SCALE_SUBPEL_BITS, 1 << SCALE_SUBPEL_BITS)
        && (1..=MAX_BLOCK_DIM).contains(&w)
        && (1..=MAX_BLOCK_DIM).contains(&h)
        && params.first_x <= params.last_x
        && params.first_y <= params.last_y
        && params
            .start_x
            .checked_add((w as i32 - 1) << SCALE_SUBPEL_BITS)
            .is_some()
        && output_stride >= w
        && (h - 1)
            .checked_mul(output_stride)
            .and_then(|end| end.checked_add(w))
            .is_some_and(|end| end <= out.len())
    {
        let window = block::Window::new(params.interp, w, h, [params.start_x, params.start_y]);
        if let Some(origin) = window.origin(reference.geometry(), params.bounds()) {
            let blk = window.block(src, reference.stride_samples(), origin);
            observer.window("direct");
            eight_bit::put_observed(backend, &blk, out, output_stride, observer);
            return Ok(());
        }
        if let Some(view) = reference.as_u8()
            && block::with_block_route(
                backend,
                &window,
                &view,
                params.bounds(),
                0,
                |block, route| {
                    observer.window(route);
                    eight_bit::put_observed(backend, block, out, output_stride, observer);
                },
            )
            .is_some()
        {
            return Ok(());
        }
    }
    crate::intra_dc_math::validate_sample_type::<O>(params.bit_depth)?;
    validate_subpel_params(params)?;
    validate_output_len(params, output.len(), output_stride)?;
    let sink = if let Some(out) = O::u8_slice_mut(&mut *output) {
        Sink::Put {
            output: out,
            stride: output_stride,
        }
    } else if let Some(out) = O::u16_slice_mut(output) {
        Sink::PutWide {
            output: out,
            stride: output_stride,
            max: params.bit_depth.max_sample(),
        }
    } else {
        return Err(ReconError::SampleTypeUnsupportedBitDepth {
            sample_type: O::TYPE_NAME,
            bit_depth: params.bit_depth,
        });
    };
    block::predict(backend, reference, params, sink, None, observer);
    Ok(())
}

fn validate_output_len(
    params: &SubpelPredictParams,
    len: usize,
    output_stride: usize,
) -> Result<()> {
    if output_stride < params.w {
        return Err(ReconError::StrideTooSmall {
            stride_samples: output_stride,
            storage_width: params.w,
        });
    }
    let output_len = (params.h - 1)
        .checked_mul(output_stride)
        .and_then(|n| n.checked_add(params.w))
        .ok_or(ReconError::ArithmeticOverflow {
            context: "strided subpel output sample count",
        })?;
    if len < output_len {
        return Err(ReconError::BufferLengthMismatch {
            expected: output_len,
            actual: len,
        });
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn subpel_predict_block_compound_intermediate<T: ReconSample>(
    reference: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
) -> Result<Vec<i32>> {
    validate_subpel_params(params)?;
    let mut output = vec![0; params.w * params.h];
    subpel_predict_block_compound_intermediate_into(
        reference,
        params,
        None,
        &mut output,
        params.w,
    )?;
    Ok(output)
}

#[cfg(test)]
pub(crate) fn subpel_predict_block_compound_intermediate_into<
    T: ReconSample,
    P: CompoundPredictor,
>(
    reference: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
    scratch: Option<&mut [i16]>,
    output: &mut [P],
    output_stride: usize,
) -> Result<()> {
    subpel_predict_block_compound_intermediate_into_with(
        crate::test_backend(),
        reference,
        params,
        scratch,
        output,
        output_stride,
    )
}

/// Writes one compound intermediate predictor into strided storage using `backend`.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
pub fn subpel_predict_block_compound_intermediate_into_with<
    T: ReconSample,
    P: CompoundPredictor,
>(
    backend: SimdBackend,
    reference: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
    scratch: Option<&mut [i16]>,
    output: &mut [P],
    output_stride: usize,
) -> Result<()> {
    predict_compound_intermediate(
        backend,
        reference,
        params,
        scratch,
        output,
        output_stride,
        &mut (),
    )
}

#[inline]
fn predict_compound_intermediate<T: ReconSample, P: CompoundPredictor>(
    backend: SimdBackend,
    reference: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
    scratch: Option<&mut [i16]>,
    output: &mut [P],
    output_stride: usize,
    observer: &mut impl ObserveRoute,
) -> Result<()> {
    validate_subpel_params(params)?;
    validate_output_len(params, output.len(), output_stride)?;
    let sink = match P::slice_mut(output) {
        Ok(output) => Sink::Prep {
            output,
            stride: output_stride,
        },
        Err(output) => {
            narrow_admitted(reference, params)?;
            Sink::PrepNarrow {
                output,
                stride: output_stride,
            }
        }
    };
    block::predict(backend, reference, params, sink, scratch, observer);
    Ok(())
}

/// A § 7.13.3.18 compound predictor sample: `i32` at every bit depth, or `i16` for eight-bit references, whose predictors span `-5132..=9212`.
pub trait CompoundPredictor: Copy + sealed::Sealed {
    /// `Ok` of `i32` storage, `Err` of `i16` storage.
    #[doc(hidden)]
    fn slice(values: &[Self]) -> core::result::Result<&[i32], &[i16]>;
    /// `Self::slice` of mutable storage.
    #[doc(hidden)]
    fn slice_mut(values: &mut [Self]) -> core::result::Result<&mut [i32], &mut [i16]>;
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for i16 {}
    impl Sealed for i32 {}
}

impl CompoundPredictor for i32 {
    fn slice(values: &[i32]) -> core::result::Result<&[i32], &[i16]> {
        Ok(values)
    }
    fn slice_mut(values: &mut [i32]) -> core::result::Result<&mut [i32], &mut [i16]> {
        Ok(values)
    }
}

impl CompoundPredictor for i16 {
    fn slice(values: &[i16]) -> core::result::Result<&[i32], &[i16]> {
        Err(values)
    }
    fn slice_mut(values: &mut [i16]) -> core::result::Result<&mut [i32], &mut [i16]> {
        Err(values)
    }
}

fn narrow_admitted<T: ReconSample>(
    reference: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
) -> Result<()> {
    if params.bit_depth == BitDepth::Eight && reference.as_u8().is_some() {
        return Ok(());
    }
    Err(ReconError::SampleTypeUnsupportedBitDepth {
        sample_type: "i16",
        bit_depth: params.bit_depth,
    })
}

fn validate_compound_average<P>(
    params: &SubpelPredictParams,
    pred0: &[P],
    output_len: usize,
    output_stride: usize,
) -> Result<()> {
    validate_subpel_params(params)?;
    let sample_count = params
        .w
        .checked_mul(params.h)
        .ok_or(ReconError::ArithmeticOverflow {
            context: "compound prediction sample count",
        })?;
    if pred0.len() != sample_count {
        return Err(ReconError::BufferLengthMismatch {
            expected: sample_count,
            actual: pred0.len(),
        });
    }
    validate_output_len(params, output_len, output_stride)
}

/// Produces and blends the second compound predictor into caller-owned strided `O` output using caller-selected `backend`.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
#[inline]
#[expect(clippy::too_many_arguments)]
pub fn subpel_predict_block_compound_average_strided_into_with<
    T: ReconSample,
    P: CompoundPredictor,
    O: ReconSample,
>(
    backend: SimdBackend,
    reference: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
    pred0: &[P],
    cwp_weight: i16,
    scratch: Option<&mut [i16]>,
    output: &mut [O],
    output_stride: usize,
) -> Result<()> {
    predict_compound_average(
        backend,
        reference,
        params,
        pred0,
        cwp_weight,
        scratch,
        output,
        output_stride,
        &mut (),
    )
}

#[inline]
#[expect(clippy::too_many_arguments)]
fn predict_compound_average<T: ReconSample, P: CompoundPredictor, O: ReconSample>(
    backend: SimdBackend,
    reference: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
    pred0: &[P],
    cwp_weight: i16,
    scratch: Option<&mut [i16]>,
    output: &mut [O],
    output_stride: usize,
    observer: &mut impl ObserveRoute,
) -> Result<()> {
    crate::intra_dc_math::validate_sample_type::<O>(params.bit_depth)?;
    validate_compound_average(params, pred0, output.len(), output_stride)?;
    let forward = i32::from(cwp_weight);
    let sink = if let Some(output) = O::u8_slice_mut(&mut *output) {
        match P::slice(pred0) {
            Ok(pred0) => Sink::Average {
                pred0,
                forward,
                output,
                stride: output_stride,
            },
            Err(pred0) => {
                narrow_admitted(reference, params)?;
                Sink::AverageNarrow {
                    pred0,
                    forward,
                    output,
                    stride: output_stride,
                }
            }
        }
    } else if let Some(output) = O::u16_slice_mut(output) {
        let Ok(pred0) = P::slice(pred0) else {
            return Err(ReconError::SampleTypeUnsupportedBitDepth {
                sample_type: "i16",
                bit_depth: params.bit_depth,
            });
        };
        Sink::AverageWide {
            pred0,
            forward,
            output,
            stride: output_stride,
            max: params.bit_depth.max_sample(),
        }
    } else {
        return Err(ReconError::SampleTypeUnsupportedBitDepth {
            sample_type: O::TYPE_NAME,
            bit_depth: params.bit_depth,
        });
    };
    block::predict(backend, reference, params, sink, scratch, observer);
    Ok(())
}

#[cfg(test)]
#[doc(hidden)]
#[inline]
pub(crate) fn subpel_predict_block_compound_average_fast_validated_strided_into<
    T: ReconSample,
    O: ReconSample,
>(
    reference0: &PlaneSlice<'_, T>,
    params0: &SubpelPredictParams,
    reference1: &PlaneSlice<'_, T>,
    params1: &SubpelPredictParams,
    cwp_weight: i16,
    output: &mut [O],
    output_stride: usize,
) -> Result<bool> {
    subpel_predict_block_compound_average_fast_validated_strided_into_with(
        crate::test_backend(),
        reference0,
        params0,
        reference1,
        params1,
        cwp_weight,
        output,
        output_stride,
    )
}

/// Fast compound dispatch for unscaled blocks using `backend`.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
#[doc(hidden)]
#[inline]
#[expect(clippy::too_many_arguments)]
pub fn subpel_predict_block_compound_average_fast_validated_strided_into_with<
    T: ReconSample,
    O: ReconSample,
>(
    backend: SimdBackend,
    reference0: &PlaneSlice<'_, T>,
    params0: &SubpelPredictParams,
    reference1: &PlaneSlice<'_, T>,
    params1: &SubpelPredictParams,
    cwp_weight: i16,
    output: &mut [O],
    output_stride: usize,
) -> Result<bool> {
    predict_compound_pair(
        backend,
        reference0,
        params0,
        reference1,
        params1,
        cwp_weight,
        output,
        output_stride,
        &mut (),
    )
}

#[inline]
#[expect(clippy::too_many_arguments)]
fn predict_compound_pair<T: ReconSample, O: ReconSample>(
    backend: SimdBackend,
    reference0: &PlaneSlice<'_, T>,
    params0: &SubpelPredictParams,
    reference1: &PlaneSlice<'_, T>,
    params1: &SubpelPredictParams,
    cwp_weight: i16,
    output: &mut [O],
    output_stride: usize,
    observer: &mut impl ObserveRoute,
) -> Result<bool> {
    crate::intra_dc_math::validate_sample_type::<O>(params0.bit_depth)?;
    if !fast_admitted(params0, params1) {
        return Ok(false);
    }
    validate_output_len(params0, output.len(), output_stride)?;
    let windows =
        [params0, params1].map(|p| block::Window::new(p.interp, p.w, p.h, [p.start_x, p.start_y]));
    let bounds = [params0.bounds(), params1.bounds()];
    let clip = (i32::from(cwp_weight), params0.bit_depth.max_sample());
    Ok(compound_windows(
        backend,
        [reference0, reference1],
        windows,
        bounds,
        clip,
        output,
        output_stride,
        observer,
    ))
}

#[expect(clippy::inline_always)]
#[inline(always)]
#[expect(clippy::too_many_arguments)]
fn compound_windows<T: ReconSample, O: ReconSample>(
    backend: SimdBackend,
    references: [&PlaneSlice<'_, T>; 2],
    windows: [block::Window; 2],
    bounds: [[i32; 4]; 2],
    clip: (i32, u16),
    output: &mut [O],
    output_stride: usize,
    observer: &mut impl ObserveRoute,
) -> bool {
    if let (Some(o0), Some(o1)) = (
        windows[0].origin(references[0].geometry(), bounds[0]),
        windows[1].origin(references[1].geometry(), bounds[1]),
    ) {
        if let (Some(s0), Some(s1)) = (
            T::u8_slice(references[0].samples()),
            T::u8_slice(references[1].samples()),
        ) {
            let b0 = windows[0].block(s0, references[0].stride_samples(), o0);
            let b1 = windows[1].block(s1, references[1].stride_samples(), o1);
            observer.window("direct");
            return block::compound_blocks(
                backend,
                [&b0, &b1],
                clip,
                output,
                output_stride,
                observer,
            );
        }
        if let (Some(s0), Some(s1)) = (
            T::u16_slice(references[0].samples()),
            T::u16_slice(references[1].samples()),
        ) {
            let b0 = windows[0].block(s0, references[0].stride_samples(), o0);
            let b1 = windows[1].block(s1, references[1].stride_samples(), o1);
            observer.window("direct");
            return block::compound_blocks(
                backend,
                [&b0, &b1],
                clip,
                output,
                output_stride,
                observer,
            );
        }
    }
    compound_windows_emulated(
        backend,
        references,
        windows,
        bounds,
        clip,
        output,
        output_stride,
        observer,
    )
}

#[cold]
#[inline(never)]
#[expect(clippy::too_many_arguments)]
fn compound_windows_emulated<T: ReconSample, O: ReconSample>(
    backend: SimdBackend,
    references: [&PlaneSlice<'_, T>; 2],
    windows: [block::Window; 2],
    bounds: [[i32; 4]; 2],
    clip: (i32, u16),
    output: &mut [O],
    output_stride: usize,
    observer: &mut impl ObserveRoute,
) -> bool {
    if let [Some(first), Some(second)] = references.map(PlaneSlice::as_u8) {
        block::compound_emulated(
            backend,
            [&first, &second],
            windows,
            bounds,
            clip,
            output,
            output_stride,
            observer,
        )
    } else if let [Some(first), Some(second)] = references.map(PlaneSlice::as_u16) {
        block::compound_emulated(
            backend,
            [&first, &second],
            windows,
            bounds,
            clip,
            output,
            output_stride,
            observer,
        )
    } else {
        false
    }
}

std::thread_local! {
    static COMPOUND_PRED0: std::cell::Cell<Vec<i32>> = const { std::cell::Cell::new(Vec::new()) };
    static COMPOUND_PRED0_NARROW: std::cell::Cell<Vec<i16>> =
        const { std::cell::Cell::new(Vec::new()) };
}

#[inline]
pub(super) fn with_scratch_slot<T: Copy + Default, R>(
    slot: &std::cell::Cell<Vec<T>>,
    len: usize,
    f: impl FnOnce(&mut [T]) -> R,
) -> R {
    let mut storage = slot.take();
    if storage.len() < len {
        storage.resize(len, T::default());
    }
    let result = f(&mut storage[..len]);
    slot.set(storage);
    result
}

pub(super) fn with_compound_pred0_narrow<R>(len: usize, f: impl FnOnce(&mut [i16]) -> R) -> R {
    COMPOUND_PRED0_NARROW.with(|slot| with_scratch_slot(slot, len, f))
}

pub(super) fn with_compound_pred0<R>(len: usize, f: impl FnOnce(&mut [i32]) -> R) -> R {
    COMPOUND_PRED0.with(|slot| with_scratch_slot(slot, len, f))
}

#[doc(hidden)]
#[inline]
#[cfg(test)]
pub(crate) fn subpel_compound_cell<T: ReconSample, O: ReconSample>(
    references: [&PlaneSlice<'_, T>; 2],
    interp: InterpolationFilter,
    size: usize,
    placements: [CellPlacement; 2],
    (cwp_weight, bit_depth): (i16, BitDepth),
    output: &mut [O],
    stride: usize,
) -> bool {
    let forward = i32::from(cwp_weight);
    let fits = stride >= size
        && size
            .checked_sub(1)
            .is_some_and(|rows| rows * stride + size <= output.len());
    if !fits {
        return false;
    }
    let clip = (forward, bit_depth.max_sample());
    if let ([Some(first), Some(second)], Some(output)) =
        (references.map(PlaneSlice::as_u8), O::u8_slice_mut(output))
    {
        let references = [&first, &second];
        return cell::compound_at(
            crate::test_backend(),
            references,
            interp,
            size,
            placements,
            clip,
            output,
            stride,
        );
    }
    let ([Some(first), Some(second)], Some(output)) =
        (references.map(PlaneSlice::as_u16), O::u16_slice_mut(output))
    else {
        return false;
    };
    cell::compound_at(
        crate::test_backend(),
        [&first, &second],
        interp,
        size,
        placements,
        clip,
        output,
        stride,
    )
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn fast_admitted(params0: &SubpelPredictParams, params1: &SubpelPredictParams) -> bool {
    let unscaled = |params: &SubpelPredictParams| {
        params.step_x == 1 << SCALE_SUBPEL_BITS
            && params.step_y == 1 << SCALE_SUBPEL_BITS
            && params
                .start_x
                .checked_add((params.w as i32 - 1) << SCALE_SUBPEL_BITS)
                .is_some()
    };
    let span = |params: &SubpelPredictParams| {
        (i64::from(params.last_x) - i64::from(params.first_x))
            | (i64::from(params.last_y) - i64::from(params.first_y))
    };
    span(params0) | span(params1) >= 0
        && (1..=MAX_BLOCK_DIM).contains(&params0.w)
        && (1..=MAX_BLOCK_DIM).contains(&params0.h)
        && (params0.w, params0.h, params0.bit_depth) == (params1.w, params1.h, params1.bit_depth)
        && unscaled(params0)
        && unscaled(params1)
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn plane_bounded<T: ReconSample>(
    reference: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
) -> SubpelPredictParams {
    let (last_column, last_row) = (
        reference.width() as i32 - 1,
        reference.readable_rows() as i32 - 1,
    );
    SubpelPredictParams {
        first_x: params.first_x.max(0).min(last_column),
        first_y: params.first_y.max(0).min(last_row),
        last_x: params.last_x.max(0).min(last_column),
        last_y: params.last_y.max(0).min(last_row),
        ..*params
    }
}

std::thread_local! {
    static SUBPEL_INTERMEDIATE: std::cell::Cell<Vec<i16>> = const { std::cell::Cell::new(Vec::new()) };
}

fn with_subpel_intermediate<R>(len: usize, f: impl FnOnce(&mut [i16]) -> R) -> R {
    SUBPEL_INTERMEDIATE.with(|slot| with_scratch_slot(slot, len, f))
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn validate_subpel_params(params: &SubpelPredictParams) -> Result<usize> {
    let SubpelPredictParams {
        w,
        h,
        start_x,
        step_x,
        step_y,
        first_x,
        first_y,
        last_x,
        last_y,
        ..
    } = *params;

    if w == 0 || h == 0 {
        return Err(ReconError::ZeroDimension {
            field: if w == 0 {
                "subpel block width"
            } else {
                "subpel block height"
            },
        });
    }
    if w > MAX_BLOCK_DIM || h > MAX_BLOCK_DIM {
        return Err(ReconError::InvalidParameter {
            context: "subpel block dimension exceeds 256",
        });
    }
    if step_x < 0 || step_y < 0 {
        return Err(ReconError::InvalidParameter {
            context: "subpel step must be non-negative",
        });
    }
    if !(MIN_SCALE_STEP..=MAX_SCALE_STEP).contains(&step_x)
        || !(MIN_SCALE_STEP..=MAX_SCALE_STEP).contains(&step_y)
    {
        return Err(ReconError::ArithmeticOverflow {
            context: "subpel step outside AV2 reference-scaling range",
        });
    }
    if (i64::from(last_x) - i64::from(first_x)) | (i64::from(last_y) - i64::from(first_y)) < 0 {
        return Err(ReconError::InvalidBounds {
            context: "subpel reference clip bounds",
        });
    }
    start_x
        .checked_add((w as i32 - 1) * step_x)
        .ok_or(ReconError::ArithmeticOverflow {
            context: "subpel horizontal coordinate",
        })?;
    Ok(
        ((((h as i32 - 1) * step_y + (1 << SCALE_SUBPEL_BITS) - 1) >> SCALE_SUBPEL_BITS) + 8)
            as usize,
    )
}

fn scaled_position(start: i32, step: i32, index: usize) -> i32 {
    start + step * index as i32
}

#[cfg(test)]
mod tests;
