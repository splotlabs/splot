// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 reconstruction primitives and frame/workspace storage.
//! Licensed under PolyForm Noncommercial 1.0.0; commercial use requires a separate written license.

#![expect(
    clippy::inline_always,
    reason = "a kernel helper compiles for the target features of its kernel only when it inlines there"
)]
#![expect(
    clippy::too_many_arguments,
    reason = "a kernel takes its backend, planes, strides and block geometry as separate values"
)]

macro_rules! pub_getters {
    () => {};
    ($doc:literal #[inline(always)] const fn $n:ident($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => {
        #[doc = $doc] #[inline(always)] pub const fn $n($($a)*) -> $t { $b }
        crate::pub_getters! { $($r)* }
    };
    ($doc:literal #[inline(always)] fn $n:ident($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => {
        #[doc = $doc] #[inline(always)] pub fn $n($($a)*) -> $t { $b }
        crate::pub_getters! { $($r)* }
    };
    ($doc:literal $(#[$m:meta])* const fn $n:ident($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => {
        #[doc = $doc] #[inline] $(#[$m])* pub const fn $n($($a)*) -> $t { $b }
        crate::pub_getters! { $($r)* }
    };
    ($doc:literal $(#[$m:meta])* const fn $n:ident($($a:tt)*) => $b:expr; $($r:tt)*) => {
        #[doc = $doc] #[inline] $(#[$m])* pub const fn $n($($a)*) { $b; }
        crate::pub_getters! { $($r)* }
    };
    ($doc:literal $(#[$m:meta])* fn $n:ident($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => {
        #[doc = $doc] #[inline] $(#[$m])* pub fn $n($($a)*) -> $t { $b }
        crate::pub_getters! { $($r)* }
    };
    ($doc:literal $(#[$m:meta])* fn $n:ident($($a:tt)*) => $b:block; $($r:tt)*) => {
        #[doc = $doc] #[inline] $(#[$m])* pub fn $n($($a)*) $b
        crate::pub_getters! { $($r)* }
    };
    ($doc:literal $(#[$m:meta])* fn $n:ident($($a:tt)*) => $b:expr; $($r:tt)*) => {
        #[doc = $doc] #[inline] $(#[$m])* pub fn $n($($a)*) { $b; }
        crate::pub_getters! { $($r)* }
    };
}
pub(crate) use pub_getters;

/// Resolves the active host SIMD backend for callers that do not pass one explicitly.
#[inline]
pub(crate) fn auto_backend() -> Option<splot_core::simd::SimdBackend> {
    splot_core::simd::SimdBackend::auto()
}

#[cfg(test)]
#[inline]
pub(crate) fn test_backend() -> splot_core::simd::SimdBackend {
    auto_backend().expect("supported host SIMD backend")
}

/// Advances the shared test LCG and returns its top 31 bits.
#[cfg(test)]
pub(crate) fn lcg_next(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    *state >> 33
}

/// Runs `$body` with the active test SIMD token bound to `$simd`.
#[cfg(test)]
macro_rules! baseline_simd {
    ($simd:ident => $body:expr) => {
        splot_core::with_simd!(crate::test_backend(), $simd => $body)
    };
}

#[cfg(test)]
#[path = "../../../tests/perf/kernel_backend.rs"]
mod kernel_backend;
#[cfg(test)]
#[path = "../../../tests/perf/kernel_timing.rs"]
mod kernel_timing;

mod atlas_blend;
#[cfg(target_arch = "x86_64")]
mod avx512_v4;
mod blend_mask;
#[cfg(target_arch = "x86_64")]
mod blend_recon_avx512;
mod ccso_filter;
mod cdef_filter;
mod coefficient_scan;
#[doc(hidden)]
pub mod compound_blend_v4;
mod deblock_filter;
mod dequant;
mod dequant_process;
#[doc(hidden)]
pub mod encode_v4;
mod error;
mod film_grain;
mod format;
mod frame;
#[cfg(target_arch = "x86_64")]
mod gather;
mod gdf_filter;
mod geometry;
mod intra;
mod intra_basic;
mod intra_dc_math;
mod intra_dc_subsampled;
mod intra_dip;
mod intra_directional;
mod intra_directional_angle;
mod intra_edge_filter;
mod intra_ibp_angular;
mod intra_ibp_dc;
#[cfg(test)]
mod intra_ibp_dc_oracle;
mod intra_smooth;
mod inverse_transform;
mod inverse_transform_2d;
mod inverse_transform_2d_8bit;
mod inverse_transform_2d_outer;
mod loop_restoration;
mod lr_madd;
pub mod math;
mod mhccp;
mod optflow;
mod pc_wiener;
mod plane;
mod plane_buf;
mod plane_pool;
mod sample_bytes;
#[doc(hidden)]
pub mod tip_v4;
#[cfg(test)]
#[path = "inverse_transform_reference_tests.rs"]
mod transform_reference;
pub use mhccp::{
    MHCCP_BITS, MhccpEdge, MhccpPredictor, PredictedSample, derive_mhccp_params_with,
    mul_fixed32_adapt,
};
pub use plane_buf::{LentRows, PLANE_ALIGNMENT, PlaneBuf, plane_buf};
pub use plane_pool::PlanePool;
mod reconstruct;
mod reconstruct_block;
mod reference;
#[cfg(test)]
mod restoration_test_pattern;
mod sample_range;
pub use sample_range::{CheckedRows, SummedSample, sum_samples_with, sum_samples_with_kernels};
mod secondary_transform;
mod subpel_mc;
mod transform_params;
mod views;
mod warp_prediction;
mod wide_kernels;
mod wienerns_chroma_filter;
mod wienerns_filter;
mod workspace;
mod y4m;

pub use atlas_blend::{AtlasAlphaRow, AtlasSample};
pub use blend_mask::{
    blend_diff_weighted_i16_with, blend_diff_weighted_u8_with, blend_diff_weighted_u8_with_kernels,
    blend_diff_weighted_wide_with, blend_diff_weighted_wide_with_kernels,
    blend_mask_strided_i16_with, blend_mask_strided_u8_with, blend_mask_strided_wide_with,
    blend_mask_u8_with, blend_mask_u8_with_kernels, blend_mask_wide_with,
    blend_mask_wide_with_kernels,
};
pub use ccso_filter::{
    CCSO_LUT_LEN, CCSO_OFFSET, CcsoLuma, CcsoProbe, CcsoRowConfig, CcsoSample, CcsoUnitPlanes,
    ccso_filter_unit_observed_with, ccso_filter_unit_with,
};
pub use cdef_filter::{
    CDEF_DIRECTIONS, CDEF_PADDED_AREA, CDEF_PADDED_SIDE, CDEF_PAIR_OUTPUT,
    CDEF_PAIR_SEGMENT_STRIDE, CDEF_PAIR_STRIDE, CDEF_SEGMENT_BLOCKS, CDEF_SEGMENT_STRIDE,
    CDEF_UNAVAILABLE, CDEF_UV_DIR, CdefBlockFilter, CdefLumaSegment, CdefPairSegment,
    CdefSegmentBlock, CdefSegmentOutput, CdefStrengths, CdefUnitFilters,
    cdef_direction_padded_with, cdef_filter_block_boundary_to_valid_stride_with,
    cdef_filter_block_chroma_pair_with, cdef_filter_block_interior_to_valid_stride_with,
    cdef_filter_segment_with, cdef_gather_chroma_pair_with, cdef_gather_rows_with,
    cdef_publish_chroma_pair_with, cdef_row_holds_value_with, cdef_window_flat_with,
};
#[cfg(any(test, feature = "test-oracle"))]
pub use cdef_filter::{CdefSampleTaps, CdefTap, cdef_direction, cdef_filter_sample};
pub use coefficient_scan::{
    TransformClass, coefficient_scan_position, coefficient_scan_slice, tx_class,
};
pub use deblock_filter::{
    DeblockEdge, deblock_adaptive_filter_strength, deblock_filter_max_width,
    deblock_horizontal_edges_with, deblock_side_threshold_index, deblock_vertical_edge_band_with,
    deblock_vertical_edges_with,
};
#[cfg(any(test, feature = "test-oracle"))]
pub use deblock_filter::{
    DeblockFilterChoice, DeblockSampleFilter, deblock_filter_choice, deblock_filter_choice_strided,
    deblock_sample_filter, deblock_sample_filter_strided, deblock_sample_filter_strided_4,
};
pub use dequant::{
    QuantizerDeltas, ac_quantizer, dc_quantizer, max_quantizer_index, quantizer_value,
};
pub use dequant_process::{
    CCTX_MTX, DequantBlockParams, QmDequant, QmFrameLevels, QmUserPlane, dequant_coefficient,
    dequantize_block_with, dequantize_block_with_kernels, dequantize_cctx_pair_with,
    dequantize_cctx_pair_with_kernels, qm_weighted_quantizer,
};
pub use error::{ErrorRect, ErrorSize, ReconError, Result};
pub use film_grain::{apply_film_grain, apply_film_grain_into_with};
pub use format::{BitDepth, PixelFormat, PlaneId, ReconSample};
pub use frame::{
    DecodedFrame, DecodedFrameInfo, FramePlaneSamples, FramePlanes, RetiredFramePlanes,
    SharedFrame, SharedFrameShell,
};
pub use gdf_filter::{
    GDF_INTRA_REF_DST, GDF_READ_RADIUS, GdfRunConfig, GdfTileScratch, gdf_filter_run_with,
};
pub use geometry::{OutputIndex, PlaneRect, PlaneSize};
pub use intra::{
    IntraDcEdges, IntraRectBlockSize, average_intra_predictions_strided_with,
    average_intra_predictions_with, average_intra_predictions_with_kernels,
    predict_intra_dc_rect_into, predict_intra_dc_rect_value, predict_intra_palette_into_with,
};
pub use intra_basic::{IntraPaethEdges, predict_intra_paeth_rect_into_with};
pub use intra_dc_math::resolve_divisor;
pub use intra_dc_subsampled::{
    predict_intra_dc_subsampled_rect_into, predict_intra_dc_subsampled_rect_value,
    predict_intra_dc_value_from_edge_sums,
};
pub use intra_dip::{IntraDipEdges, predict_intra_dip_rect_into_with};
pub use intra_directional::{IntraCardinalDirection, predict_intra_cardinal_directional_rect_into};
pub use intra_directional_angle::{
    IntraDirectionalAngle, IntraDirectionalAngleEdges, IntraDirectionalAngleIdifEdges,
    IntraMiddleDirectionalAngle, IntraMiddleDirectionalAngleEdges,
    IntraMiddleDirectionalAngleIdifEdges, IntraMiddleDirectionalAngleIdifMrlEdges,
    filter_intra_edge_corner, predict_intra_directional_angle_rect_into_with,
    predict_intra_directional_angle_rect_into_with_kernels,
    predict_intra_directional_angle_rect_one_sided_idif_into_with,
    predict_intra_directional_angle_rect_one_sided_idif_into_with_kernels,
    predict_intra_directional_angle_rect_one_sided_idif_mrl_into_with,
    predict_intra_directional_angle_rect_one_sided_idif_mrl_into_with_kernels,
    predict_intra_middle_directional_angle_rect_idif_into_with,
    predict_intra_middle_directional_angle_rect_idif_into_with_kernels,
    predict_intra_middle_directional_angle_rect_idif_mrl_into_with,
    predict_intra_middle_directional_angle_rect_idif_mrl_into_with_kernels,
    predict_intra_middle_directional_angle_rect_into_with,
    predict_intra_middle_directional_angle_rect_into_with_kernels,
};
pub use intra_edge_filter::apply_intra_edge_filter_with;
pub use intra_ibp_angular::{apply_ibp_dr_blend_rect_strided_with, apply_ibp_dr_blend_rect_with};
pub use intra_ibp_dc::predict_intra_ibp_dc_rect_into_with;
pub use intra_smooth::{
    IntraSmoothEdges, IntraSmoothFrameRequest, IntraSmoothMode,
    predict_intra_smooth_rect_into_with, predict_intra_smooth_rect_into_with_kernels,
};
pub use inverse_transform::{InverseTransform1dType, inverse_transform_1d};
pub use inverse_transform_2d::{
    DctWeights, InverseTransform2d, InverseTransform2dDim, inverse_transform_2d_with,
};
pub use inverse_transform_2d_8bit::{FlatDequant, InverseTransformAdd, InverseTransformAddScratch};
pub use inverse_transform_2d_outer::{
    DpcmDirection, InverseTransform2dOuter, inverse_transform_2d_outer_adjusted_with,
    inverse_transform_2d_outer_adjusted_with_kernels, inverse_transform_2d_outer_with,
    inverse_transform_2d_outer_with_scratch_and_backend,
};
pub use loop_restoration::{
    LoopRestorationPlaneBounds, LoopRestorationSource, LoopRestorationSourceBounds,
    LoopRestorationSourceSample,
};
pub use optflow::{
    OptflowScratch, OptflowSums, derive_optflow_mv_deltas_into_with,
    derive_optflow_mv_deltas_into_with_kernels, optflow_unit_8x8_with,
    optflow_unit_8x8_with_kernels, optflow_unit_delta, solve_optflow_units_with,
};
pub use pc_wiener::{
    PC_WIENER_CLASSIFY_READ_RADIUS, PC_WIENER_FILTER_TAP_RADIUS, PC_WIENER_FULL_CLASSES,
    PC_WIENER_LUT_CLASSES, PcWienerClassifyParams, PcWienerClassifyScratch, PcWienerFilter,
    PcWienerTxSkipRun, pc_wiener_classify_grid_padded_classes_into_with,
    pc_wiener_filter_block_padded_with, pc_wiener_filter_set_index, pc_wiener_subclass_table,
    transpose4,
};
pub use plane::{PLANE_BORDER, Plane, extend_plane_borders_slice};
pub use reconstruct::reconstruct_add_residual_with;
pub use reconstruct_block::{
    dequantize_with_secondary_and_backend, reconstruct_transform_block_residual_with,
    reconstruct_transform_block_residual_with_secondary_and_backend,
};
pub use reference::{
    ReferenceFrameEntries, ReferenceFrameEntry, ReferenceFrameStore, ReferenceSlot,
};
pub use sample_bytes::{
    for_each_sample_byte_chunk, visible_byte_len, write_visible_plane,
    write_visible_plane_with_kernels,
};
pub use secondary_transform::{
    SecondaryInverseTransform, SecondaryQuant, SecondaryTransformLayout,
    secondary_inverse_transform_scan_with, secondary_inverse_transform_with,
    secondary_transform_layout,
};
/// Re-export of the § 9.4 `Qm_Offset[txSz]` table for decode crates.
pub use splot_tables::tables::quantizer::QM_OFFSET;
pub use subpel_mc::{
    BilinearOverlapCarry, COMPOUND_BIAS_10BIT, CellPlacement, CompoundCells, CompoundPredictor,
    HorizontalFilter, InterpolationFilter, REFINEMV_NEIGHBORS, REFINEMV_SEARCH_AREA, SearchPlane,
    SubpelPredictParams, UnscaledPut, bilinear_area_with, cells_inside, refinemv_area_sad_with,
    refinemv_area_sad_with_kernels, refinemv_search_windows_with,
    refinemv_search_windows_with_kernels, refinemv_window_centre_with, subpel_compound_block_with,
    subpel_compound_cells_with, subpel_compound_cells_with_kernels,
    subpel_predict_bilinear_u8_with,
    subpel_predict_block_compound_average_fast_validated_strided_into_with,
    subpel_predict_block_compound_average_fast_validated_strided_into_with_kernels,
    subpel_predict_block_compound_average_strided_into_with,
    subpel_predict_block_compound_average_strided_into_with_kernels,
    subpel_predict_block_compound_intermediate_into_with,
    subpel_predict_block_compound_intermediate_into_with_kernels, subpel_predict_block_into_with,
    subpel_predict_block_strided_into_with, subpel_predict_block_strided_into_with_kernels,
    subpel_put_block_with,
};
pub use transform_params::{
    TransformPass, dpcm_direction, get_transform_1d_type, transform_shift, tx_size_index,
};
pub use views::{FrameRef, PlaneMut, PlaneRef, PlaneRefRows, PlaneSlice};
pub use warp_prediction::{
    ExtWarpOutput, IDENTITY_WARP_PARAMS, PreparedWarpPrediction, WARPED_BLOCK_SIZE,
    WarpPredictBlockParams, WarpShear, ext_warp_predict_block_with, warp_predict_block_into_with,
};
pub use wide_kernels::KernelSelection;
pub use wienerns_chroma_filter::{
    WIENER_NS_CHROMA_COEFFS, WIENER_NS_CHROMA_TAP_RADIUS, WIENER_NS_CONFIG_UV,
    WienerNsChromaFilter, WienerNsChromaLumaWindow, WienerNsChromaScratch,
    wiener_ns_chroma_luma_window_with, wiener_ns_filter_chroma_block_padded_with_luma_ds_into_with,
};
pub use wienerns_filter::{
    WIENER_NS_CONFIG_Y_PAIRS, WIENER_NS_LUMA_COEFFS, WIENER_NS_LUMA_TAP_RADIUS, WienerNsLumaFilter,
    WienerNsLumaScratch, wiener_ns_filter_luma_block_padded_cells_into_with,
    wiener_ns_filter_luma_block_padded_into_with,
};
pub use workspace::{
    CurrentFrameIntraEdges, CurrentFramePlane, CurrentFrameRect, CurrentFrameSurface,
    CurrentFrameWorkspace, InterIntraMode, IntraBlockFrame, OwnedFrameRect, PaddedPlaneMut,
    wedge_mask_into_with, wedge_mask_into_with_kernels, wedge_mask_rows, wedge_mask_strided,
    wedge_mask_unit,
};
pub use y4m::{
    Y4mChromaTag, Y4mError, Y4mFrameFormat, Y4mFrameHeader, Y4mFrameRate, Y4mResult,
    Y4mStreamHeader, Y4mWriter,
};
