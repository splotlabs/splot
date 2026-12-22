// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Audited entry trampoline and bounds-checked memory helpers for `x86-64-v4` AVX-512 kernels.

#![allow(
    unsafe_code,
    reason = "enters x86-64-v4 kernels proven by Avx512V4 and bounds-checked vector memory ops"
)]

use core::arch::x86_64::{
    __m128i, __m256i, __m512i, _mm_loadu_si128, _mm_setzero_si128, _mm_storeu_si128,
    _mm256_and_si256, _mm256_loadu_si256, _mm256_set1_epi32, _mm256_setzero_si256,
    _mm256_storeu_si256, _mm512_castsi128_si512, _mm512_i32gather_epi32, _mm512_i32gather_epi64,
    _mm512_inserti32x4, _mm512_loadu_si512, _mm512_min_epu32, _mm512_set1_epi32,
    _mm512_setzero_si512, _mm512_storeu_si512,
};

use splot_core::simd::Avx512V4;

use crate::BitDepth;
use crate::IntraRectBlockSize;
use crate::PlaneSlice;
use crate::ccso_filter::CcsoRowConfig;
use crate::dequant_process::DequantBlockParams;
use crate::film_grain::avx512::StripeV4Params;
use crate::film_grain::{ChromaMix, NoiseParams, SCALING_LUT_LEN, ScaleLut};
use crate::intra_directional_angle::lines::{LineFilter, PADDED_LEN as DIR_PADDED_LEN};
use crate::intra_smooth::{IntraSmoothMode, LANE_LEN as SMOOTH_LANE_LEN};
use crate::inverse_transform_2d_8bit::{FlatDequant, InverseTransformAdd};
use crate::optflow::OptflowSums;
use crate::secondary_transform::IstKernel;
use crate::subpel_mc::block::{Block, Sink, Window};
use crate::subpel_mc::cell::{Cell, Plane, Shape, Written};
use crate::warp_prediction::eight_bit::{RowProjection, Window as WarpWindow};
use crate::warp_prediction::{ProjectedCenter, WarpPredictBlockParams};

macro_rules! v4_loads {
    ($($name:ident($ty:ty; $n:literal) -> $vec:ty = $intr:ident;)*) => {
        $(
            #[inline]
            #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
            pub(crate) fn $name(src: &[$ty; $n]) -> $vec {
                const { assert!(size_of::<[$ty; $n]>() == size_of::<$vec>()) };
                unsafe { $intr(src.as_ptr().cast()) } // SAFETY: fixed-size array matches vector width.
            }
        )*
    };
}

macro_rules! v4_stores {
    ($($name:ident($ty:ty; $n:literal, $vec:ty) = $intr:ident;)*) => {
        $(
            #[inline]
            #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
            pub(crate) fn $name(dst: &mut [$ty; $n], val: $vec) {
                const { assert!(size_of::<[$ty; $n]>() == size_of::<$vec>()) };
                unsafe { $intr(dst.as_mut_ptr().cast(), val) } // SAFETY: fixed-size array matches vector width.
            }
        )*
    };
}

v4_loads! {
    load_u8x64(u8; 64) -> __m512i = _mm512_loadu_si512;
    load_u16x32(u16; 32) -> __m512i = _mm512_loadu_si512;
    load_i16x32(i16; 32) -> __m512i = _mm512_loadu_si512;
    load_i32x16(i32; 16) -> __m512i = _mm512_loadu_si512;
    load_u32x16(u32; 16) -> __m512i = _mm512_loadu_si512;
    load_u8x32(u8; 32) -> __m256i = _mm256_loadu_si256;
    load_u16x16(u16; 16) -> __m256i = _mm256_loadu_si256;
    load_i16x16(i16; 16) -> __m256i = _mm256_loadu_si256;
    load_i32x8(i32; 8) -> __m256i = _mm256_loadu_si256;
    load_u32x8(u32; 8) -> __m256i = _mm256_loadu_si256;
    load_u8x16(u8; 16) -> __m128i = _mm_loadu_si128;
    load_u16x8(u16; 8) -> __m128i = _mm_loadu_si128;
}

v4_stores! {
    store_u8x64(u8; 64, __m512i) = _mm512_storeu_si512;
    store_u16x32(u16; 32, __m512i) = _mm512_storeu_si512;
    store_i16x32(i16; 32, __m512i) = _mm512_storeu_si512;
    store_i32x16(i32; 16, __m512i) = _mm512_storeu_si512;
    store_u32x16(u32; 16, __m512i) = _mm512_storeu_si512;
    store_u8x32(u8; 32, __m256i) = _mm256_storeu_si256;
    store_u16x16(u16; 16, __m256i) = _mm256_storeu_si256;
    store_i16x16(i16; 16, __m256i) = _mm256_storeu_si256;
    store_i32x8(i32; 8, __m256i) = _mm256_storeu_si256;
    store_u32x8(u32; 8, __m256i) = _mm256_storeu_si256;
    store_u8x16(u8; 16, __m128i) = _mm_storeu_si128;
    store_u16x8(u16; 8, __m128i) = _mm_storeu_si128;
    store_i32x4(i32; 4, __m128i) = _mm_storeu_si128;
}

macro_rules! v4_loads_at {
    ($($name:ident($ty:ty; $n:literal) -> $vec:ty = $load:ident, $zero:ident;)*) => {
        $(
            #[inline]
            #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
            pub(crate) fn $name(src: &[$ty], at: usize) -> $vec {
                match src.get(at..).and_then(<[$ty]>::first_chunk::<$n>) {
                    Some(c) => $load(c),
                    None => $zero(),
                }
            }
        )*
    };
}

macro_rules! v4_stores_at {
    ($($name:ident($ty:ty; $n:literal, $vec:ty) = $store:ident;)*) => {
        $(
            #[inline]
            #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
            pub(crate) fn $name(dst: &mut [$ty], at: usize, val: $vec) {
                if let Some(out) = dst.get_mut(at..).and_then(<[$ty]>::first_chunk_mut::<$n>) {
                    $store(out, val);
                }
            }
        )*
    };
}

v4_loads_at! {
    load_u8x64_at(u8; 64) -> __m512i = load_u8x64, _mm512_setzero_si512;
    load_u8x32_at(u8; 32) -> __m256i = load_u8x32, _mm256_setzero_si256;
    load_u8x16_at(u8; 16) -> __m128i = load_u8x16, _mm_setzero_si128;
    load_u16x16_at(u16; 16) -> __m256i = load_u16x16, _mm256_setzero_si256;
    load_i32x16_at(i32; 16) -> __m512i = load_i32x16, _mm512_setzero_si512;
    load_i32x8_at(i32; 8) -> __m256i = load_i32x8, _mm256_setzero_si256;
}

v4_stores_at! {
    store_u8x16_at(u8; 16, __m128i) = store_u8x16;
    store_u16x16_at(u16; 16, __m256i) = store_u16x16;
    store_i32x16_at(i32; 16, __m512i) = store_i32x16;
    store_i32x8_at(i32; 8, __m256i) = store_i32x8;
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn pack_i128x4(r0: __m128i, r1: __m128i, r2: __m128i, r3: __m128i) -> __m512i {
    let z = _mm512_inserti32x4::<1>(_mm512_castsi128_si512(r0), r1);
    let z = _mm512_inserti32x4::<2>(z, r2);
    _mm512_inserti32x4::<3>(z, r3)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn gather_i32x16(table: &[i32; SCALING_LUT_LEN], idx: __m512i) -> __m512i {
    let clamped = _mm512_min_epu32(idx, _mm512_set1_epi32((SCALING_LUT_LEN - 1) as i32));
    unsafe { _mm512_i32gather_epi32::<4>(clamped, table.as_ptr().cast()) } // SAFETY: unsigned min clamps every lane within table bounds.
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn gather_u64x8<const N: usize>(table: &[[u8; 8]; N], rows: __m256i) -> __m512i {
    const { assert!(N.is_power_of_two() && N <= 1 << 30) };
    let masked = _mm256_and_si256(rows, _mm256_set1_epi32(N as i32 - 1));
    unsafe { _mm512_i32gather_epi64::<8>(masked, table.as_ptr().cast()) } // SAFETY: each masked index is below `N`, so every eight-byte read lies inside `table`.
}

macro_rules! v4_entries {
    ($($(#[$meta:meta])* fn $name:ident($($arg:ident: $ty:ty),* $(,)?) $(-> $ret:ty)? => $target:path;)*) => {
        $(
            $(#[$meta])*
            #[cold]
            #[inline(never)]
            #[allow(clippy::too_many_arguments)]
            pub(crate) fn $name(_proof: Avx512V4, $($arg: $ty),*) $(-> $ret)? {
                unsafe { $target($($arg),*) } // SAFETY: `_proof` proves x86-64-v4 support and target is a safe target_feature fn.
            }
        )*
    };
}

v4_entries! {
    fn paeth_u8(size: IntraRectBlockSize, edges: (&[u8], &[u8], u16), output: &mut [u8], stride: usize) => crate::intra_basic::paeth_rows_v4_u8;
    fn paeth_u16(size: IntraRectBlockSize, edges: (&[u16], &[u16], u16), output: &mut [u16], stride: usize) => crate::intra_basic::paeth_rows_v4_u16;
    fn palette_u8(low: [u8; 16], high: Option<[u8; 16]>, map: &[u8], output: &mut [u8]) -> u8 => crate::intra::palette_lanes_v4_u8;
    fn palette_u16(low: [u8; 16], high: Option<[u8; 16]>, map: &[u8], output: &mut [u16]) -> u8 => crate::intra::palette_lanes_v4_u16;
    fn ist_8x8(kernel: Option<&IstKernel>, coefs: &[i32], wide: bool, bound: i32, shape: (usize, usize), dequant: &mut [i32]) => crate::secondary_transform::ist_8x8_v4;
    fn ist_4x4(idx: (usize, usize), coefs: &[i32], flags: (bool, i32, bool), shape: (usize, usize), dequant: &mut [i32]) => crate::secondary_transform::ist_4x4_v4;
    fn subpel_u8_predict(block: &Block<'_, u8>, sink: &mut Sink<'_>) -> bool => crate::subpel_mc::eight_bit::avx512::predict_v4;
    fn subpel_u8_put(block: &Block<'_, u8>, output: &mut [u8], stride: usize) -> bool => crate::subpel_mc::eight_bit::avx512::put_v4;
    fn subpel_u8_compound_cell(blocks: [&Block<'_, u8>; 2], forward: i32, output: &mut [u8], stride: usize) -> bool => crate::subpel_mc::eight_bit::avx512::compound_cell_v4;
    fn subpel_u8_compound_windows(views: [&PlaneSlice<'_, u8>; 2], windows: &[Window; 2], bounds: [[i32; 4]; 2], forward: i32, output: &mut [u8], stride: usize) -> bool => crate::subpel_mc::eight_bit::avx512::compound_windows_v4;
    fn subpel_u8_program(planes: &mut [Option<Plane<'_, '_, u8>>; 2], shape: &Shape, cells: &[Cell], clip: (i32, u16)) -> Written => crate::subpel_mc::eight_bit::avx512::program_v4;
    fn subpel_u8_still_average64(blocks: [&Block<'_, u8>; 2], output: &mut [u8], stride: usize) => crate::subpel_mc::eight_bit::avx512::still_average64_v4;
    fn subpel_u16_predict(block: &Block<'_, u16>, sink: &mut Sink<'_>) -> bool => crate::subpel_mc::sixteen_bit::avx512::predict_v4;
    fn subpel_u16_compound_cell(blocks: [&Block<'_, u16>; 2], clip: (i32, u16), output: &mut [u16], stride: usize) -> bool => crate::subpel_mc::sixteen_bit::avx512::compound_cell_v4;
    fn subpel_u16_compound_windows(views: [&PlaneSlice<'_, u16>; 2], windows: &[Window; 2], bounds: [[i32; 4]; 2], clip: (i32, u16), output: &mut [u16], stride: usize) -> bool => crate::subpel_mc::sixteen_bit::avx512::compound_windows_v4;
    fn subpel_u16_program(planes: &mut [Option<Plane<'_, '_, u16>>; 2], shape: &Shape, cells: &[Cell], clip: (i32, u16)) -> Written => crate::subpel_mc::sixteen_bit::avx512::program_v4;
    fn itx_u8(shape: &InverseTransformAdd, dequant: Option<FlatDequant>, coeffs: &[i32], rows8: bool, dst: &mut [u8], stride: usize, scratch: &mut [i32; 32 * 32]) -> bool => crate::inverse_transform_2d_8bit::avx512::transform_u8_v4;
    fn itx_residual(shape: &InverseTransformAdd, dequant: Option<FlatDequant>, coeffs: &[i32], bit_depth: BitDepth, residual: &mut [i32], scratch: &mut [i32; 32 * 32]) -> bool => crate::inverse_transform_2d_8bit::avx512::transform_residual_v4;
    fn itx_words(shape: &InverseTransformAdd, dequant: Option<FlatDequant>, coeffs: &[i32], rows8: bool, block: (&mut [u16], usize, BitDepth), scratch: &mut [i32; 32 * 32]) -> bool => crate::inverse_transform_2d_8bit::avx512::transform_words_v4;
    fn blend_mask_u8(output: &mut [u8], stride: usize, preds: [&[i16]; 2], mask: &[u8], size: (usize, usize)) -> bool => crate::blend_recon_avx512::blend_mask_u8_v4;
    fn blend_diff_weighted_u8(output: &mut [u8], stride: usize, preds: [&[i16]; 2], size: (usize, usize), inverse: bool, chroma: Option<(&mut [u8], usize, (u32, u32))>) -> bool => crate::blend_recon_avx512::blend_diff_weighted_u8_v4;
    fn blend_mask_wide_u16(output: &mut [u16], stride: usize, preds: [&[i32]; 2], mask: &[u8], size: (usize, usize), max: i32) -> bool => crate::blend_recon_avx512::blend_mask_wide_u16_v4;
    fn blend_diff_weighted_wide_u16(output: &mut [u16], stride: usize, preds: [&[i32]; 2], size: (usize, usize), params: (bool, i32, (i32, u32)), chroma: Option<(&mut [u8], usize, (u32, u32))>) -> bool => crate::blend_recon_avx512::blend_diff_weighted_wide_u16_v4;
    fn subsample_mask(luma: &[u8], stride: usize, mask: &mut [u8], w: usize, sub_y: u32) -> bool => crate::blend_recon_avx512::subsample_mask_v4;
    fn bawp_u8(rows: &mut [u8], st: usize, wid: usize, hgt: usize, alpha: i16, beta: i32) -> bool => crate::blend_recon_avx512::bawp_u8_v4;
    fn bawp_u16(rows: &mut [u16], st: usize, wid: usize, hgt: usize, alpha: i16, beta: i32, max: i32) -> bool => crate::blend_recon_avx512::bawp_u16_v4;
    fn interintra_u8_block(rows: &mut [u8], st: usize, intra: &[u8], intra_st: usize, size: (usize, usize), mask: (&[u8], usize, Option<&[u8]>)) -> bool => crate::blend_recon_avx512::interintra_u8_block_v4;
    fn interintra_u16_block(rows: &mut [u16], st: usize, intra: &[u16], intra_st: usize, size: (usize, usize), mask: (&[u8], usize, Option<&[u8]>)) -> bool => crate::blend_recon_avx512::interintra_u16_block_v4;
    fn add_constant_u8_rows(samples: &mut [u8], geom: (usize, usize, usize, usize), residual: i32) -> bool => crate::blend_recon_avx512::add_constant_u8_rows_v4;
    fn refinemv_search_bytes(windows: [&[u8]; 2], geometry: [usize; 2], allow_center: bool) -> (i32, i32) => crate::subpel_mc::search_avx512::search_bytes_v4;
    fn refinemv_window_u8(source: &[u8], at: [usize; 2], size: [usize; 2], phases: [u8; 2], output: &mut [u8]) -> bool => crate::subpel_mc::search_avx512::window_u8_v4;
    fn film_grain_stripe_u8(src_samples: &[u8], src_stride: usize, luma_samples: &[u8], luma_stride: usize, dst_samples: &mut [u8], dst_stride: usize, fresh_stripe: &[i16], old_stripe: &[i16], stripe_width: usize, noise_scratch: &mut [i16], index_scratch: &mut [i16], lut: &ScaleLut, cfg: StripeV4Params) => crate::film_grain::avx512::apply_stripe_u8_v4;
    fn film_grain_stripe_u16(src_samples: &[u16], src_stride: usize, luma_samples: &[u16], luma_stride: usize, dst_samples: &mut [u16], dst_stride: usize, fresh_stripe: &[i16], old_stripe: &[i16], stripe_width: usize, noise_scratch: &mut [i16], index_scratch: &mut [i16], lut: &ScaleLut, cfg: StripeV4Params) => crate::film_grain::avx512::apply_stripe_u16_v4;
    fn film_grain_blend_row(output: &mut [i16], old: &[i16], new: &[i16], weights: [i16; 2], range: (i32, i32)) => crate::film_grain::avx512::blend_noise_row_v4;
    fn film_grain_chroma_index_u8(index: &mut [i16], chroma: &[u8], luma: &[u8], sub_x: usize, mix: Option<ChromaMix>, max_index: i32) => crate::film_grain::avx512::chroma_index_row_v4_u8;
    fn film_grain_chroma_index_u16(index: &mut [i16], chroma: &[u16], luma: &[u16], sub_x: usize, mix: Option<ChromaMix>, max_index: i32) => crate::film_grain::avx512::chroma_index_row_v4_u16;
    fn film_grain_scale_index(scale: &mut [i16], index: &[i16], table: &[u8; 256], extra_bits: u8) => crate::film_grain::avx512::scale_index_row_v4;
    fn film_grain_add_noise_u8(dst: &mut [u8], src: &[u8], scale: &[i16], noise: &[i16], params: NoiseParams) => crate::film_grain::avx512::add_noise_row_v4_u8;
    fn film_grain_add_noise_u16(dst: &mut [u16], src: &[u16], scale: &[i16], noise: &[i16], params: NoiseParams) => crate::film_grain::avx512::add_noise_row_v4_u16;
    fn film_grain_add_luma_u8(dst: &mut [u8], src: &[u8], lut: &ScaleLut, noise: &[i16], params: NoiseParams) => crate::film_grain::avx512::add_luma_noise_row_v4_u8;
    fn film_grain_add_luma_u16(dst: &mut [u16], src: &[u16], lut: &ScaleLut, noise: &[i16], params: NoiseParams) => crate::film_grain::avx512::add_luma_noise_row_v4_u16;
    fn film_grain_add_wide_u8(dst: &mut [u8], src: &[u8], index: Option<&[i16]>, noise: &[i16], coarse: &[i32; SCALING_LUT_LEN], bit_depth: u8, params: NoiseParams) => crate::film_grain::avx512::add_wide_scale_noise_row_v4_u8;
    fn film_grain_add_wide_u16(dst: &mut [u16], src: &[u16], index: Option<&[i16]>, noise: &[i16], coarse: &[i32; SCALING_LUT_LEN], bit_depth: u8, params: NoiseParams) => crate::film_grain::avx512::add_wide_scale_noise_row_v4_u16;
    fn wienerns_downsample_u8(mode: u8, output: &mut [u16], output_stride: usize, source: &[&[u8]], scale_y: usize) -> bool => crate::wienerns_chroma_filter::avx512::downsample_window_u8_v4;
    fn ccso_unit_u16(dst: &mut [u16], dst_geom: (usize, usize, usize), luma: &[u16], luma_geom: (usize, usize, usize, usize), y_range: (usize, usize), col_span: (usize, usize), luma_y_clamp: (usize, usize), sub_y: usize, bo_only: bool, config: &CcsoRowConfig) -> bool => crate::ccso_filter::avx512::ccso_unit_u16_v4;
    fn sample_peak_u16(samples: &[u16], max: u16) -> bool => crate::sample_range::u16_peak_exceeds_v4;
    fn sample_sum_u8(samples: &[u8], every_second: bool) -> u32 => crate::sample_range::sum_u8_v4;
    fn sample_sum_u16(samples: &[u16], every_second: bool) -> u32 => crate::sample_range::sum_u16_v4;
    fn sample_sum_i16(samples: &[i16], every_second: bool) -> u32 => crate::sample_range::sum_i16_v4;
    fn sample_bytes_le16(words: &[u16], out: &mut [u8]) => crate::sample_bytes::le16_u16_to_bytes_v4;
    fn warp_section_u8(window: &WarpWindow<'_>, shear: [i32; 4], phases: [i32; 2], round1: u32) -> [[i32; 8]; 8] => crate::warp_prediction::avx512::section_u8_v4;
    fn warp_clipped_u8(reference: &PlaneSlice<'_, u8>, params: &WarpPredictBlockParams, projected: &ProjectedCenter, shear: [i32; 4], phases: [i32; 2], round1: u32) -> Option<[[i32; 8]; 8]> => crate::warp_prediction::avx512::clipped_u8_v4;
    fn warp_put_row_u8(reference: &PlaneSlice<'_, u8>, projection: &RowProjection, shear: [i32; 4], sections: usize, stride: usize, output: &mut [u8]) -> u64 => crate::warp_prediction::avx512::put_row_u8_v4;
    fn smooth_u16(size: IntraRectBlockSize, mode: IntraSmoothMode, corners: [u16; 2], left: &[u16; SMOOTH_LANE_LEN], above: &[u16], output: &mut [u16], stride: usize) => crate::intra_smooth::avx512::smooth_u16_v4;
    fn directional_full_line_u8(window: &[u8], taps: [i8; 4], out: &mut [u8]) => crate::intra_directional_angle::lines::avx512::full_line_u8_v4;
    fn directional_block_u8(edge_samples: &[u8; DIR_PADDED_LEN], edge_end: usize, filter: LineFilter, step: usize, mrl: usize, len: usize, count: usize, out: &mut [u8], stride: usize) => crate::intra_directional_angle::lines::avx512::block_lines_u8_v4;
    fn directional_transpose_u8(width: usize, height: usize, columns: &[u8], output: &mut [u8], stride: usize) => crate::intra_directional_angle::lines::avx512::transpose_u8_v4;
    fn directional_transpose_u16(width: usize, height: usize, columns: &[u16], output: &mut [u16], stride: usize) => crate::intra_directional_angle::lines::avx512::transpose_u16_v4;
    fn optflow_unit_8x8_u16(first: (&[u16], usize), second: (&[u16], usize), bit_depth: BitDepth, distances: [i32; 2], threshold: u32, sums: &mut OptflowSums, lane: usize) -> bool => crate::optflow::avx512::optflow_unit_8x8_u16_v4;
    fn optflow_tile_u8(preds: [&[u8]; 2], starts: [usize; 2], stride: usize, size: [usize; 2], distances: [i32; 2], downshift: u32, quarters: bool) -> OptflowSums => crate::optflow::avx512::optflow_tile_u8_v4;
    fn optflow_tile_u16(preds: [&[u16]; 2], starts: [usize; 2], stride: usize, size: [usize; 2], distances: [i32; 2], downshift: u32, max: u16, quarters: bool) -> OptflowSums => crate::optflow::avx512::optflow_tile_u16_v4;
    fn average_u8(primary: &mut [u8], secondary: &[u8]) => crate::intra::average_u8_v4;
    fn average_u16(primary: &mut [u16], secondary: &[u16]) => crate::intra::average_u16_v4;
    fn dequant_block(params: &DequantBlockParams, qm_weights: &[u8], quant: &[i32], out: &mut [i32]) => crate::dequant_process::dequant_block_v4;
    fn dequant_cctx_pair(params: [&DequantBlockParams; 2], qm_weights: [Option<&[u8]>; 2], quant: [&[i32]; 2], rotation: [i32; 2], u_out: &mut [i32], v_out: &mut [i32]) => crate::dequant_process::cctx::dequant_cctx_pair_v4;
    fn tip_fill_holes(planes: &mut [[i32; 324]; 3], rows: usize, cols: usize) => crate::tip_v4::fill_tip_holes_v4_impl;
    fn compound_blend_uniform_u8(pred0: &[i32], pred1: &[i32], w: usize, h: usize, max_sample: i32, output: &mut [u8], stride: usize) -> bool => crate::compound_blend_v4::blend_compound_uniform_u8_v4_impl;
    fn compound_blend_uniform_u16(pred0: &[i32], pred1: &[i32], w: usize, h: usize, max_sample: i32, output: &mut [u16], stride: usize) -> bool => crate::compound_blend_v4::blend_compound_uniform_u16_v4_impl;
    fn encode_satd_8x8_block(src: &[u16], src_stride: usize, pred: &[u16], pred_stride: usize, width: usize, height: usize) -> Option<u64> => crate::encode_v4::distortion::satd_8x8_block_v4_impl;
    fn encode_sad_u16(src: &[u16], src_stride: usize, pred: &[u16], pred_stride: usize, width: usize, height: usize) -> Option<u32> => crate::encode_v4::distortion::sad_u16_v4_impl;
    fn encode_residual_u16(src: &[u16], src_stride: usize, pred: &[u16], pred_stride: usize, width: usize, height: usize, out: &mut [i32]) -> bool => crate::encode_v4::distortion::residual_u16_v4_impl;
    fn encode_sad_row_candidates(src: &[u16], src_stride: usize, pred: &[u16], pred_stride: usize, height: usize, out: &mut [u32]) -> bool => crate::encode_v4::distortion::sad_row_candidates_v4_impl;
    fn encode_fast_bilinear_predict(pred: &[u16], pred_stride: usize, dst: &mut [u16], dims: (usize, usize), frac: (u32, u32)) -> bool => crate::encode_v4::motion::fast_bilinear_predict_v4_impl;
    fn encode_fast_bilinear_sad(src: &[u16], src_stride: usize, pred: &[u16], pred_stride: usize, dims: (usize, usize), frac: (u32, u32), row_step: usize) -> Option<u64> => crate::encode_v4::motion::fast_bilinear_sad_v4_impl;
    fn encode_sad8x8_x4(src: &[u8], src_stride: usize, refs: &[u8], ref_stride: usize, cols: usize, out: &mut [u32]) -> bool => crate::encode_v4::motion::sad8x8_x4_v4_impl;
    fn encode_downscale_row(top: &[u8], bottom: &[u8], out: &mut [u8]) -> bool => crate::encode_v4::motion::downscale_row_v4_impl;
    fn encode_pair_sum(stride: usize, out_w: usize, out_h: usize, pair_width: bool, pair_height: bool, residual: &[i32], out: &mut [i32]) -> bool => crate::encode_v4::misc::pair_sum_v4_impl;
    fn encode_wiener_pair_features(plus: &[u16], minus: &[u16], centre: &[u16], out: &mut [i32]) => crate::encode_v4::misc::pair_features_v4_impl;
    fn encode_wiener_differences(a: &[u16], b: &[u16], out: &mut [i32]) => crate::encode_v4::misc::differences_v4_impl;
    fn encode_compound_diff_mask(p0: &[u16], p1: &[u16], shift: u32, out: &mut [u8]) => crate::encode_v4::misc::compound_diff_mask_v4_impl;
    fn encode_colours_nearest_sorted(samples: &[u16], midpoints: &[u16], out: &mut [u8]) => crate::encode_v4::misc::colours_nearest_sorted_v4_impl;
}

#[cfg(test)]
macro_rules! v4_bind {
    ($($name:ident($($arg:ident: $ty:ty),*) -> $ret:ty => $target:path;)*) => {
        $(
            #[cfg(test)]
            pub(crate) fn $name(_proof: Avx512V4) -> fn($($ty),*) -> $ret {
                fn trampoline($($arg: $ty),*) -> $ret {
                    unsafe { $target($($arg),*) } // SAFETY: returned only after proving x86-64-v4 via `Avx512V4`.
                }
                trampoline
            }
        )*
    };
}

#[cfg(test)]
v4_bind! {
    bind_paeth_u8(size: IntraRectBlockSize, edges: (&[u8], &[u8], u16), output: &mut [u8], stride: usize) -> () => crate::intra_basic::paeth_rows_v4_u8;
    bind_paeth_u16(size: IntraRectBlockSize, edges: (&[u16], &[u16], u16), output: &mut [u16], stride: usize) -> () => crate::intra_basic::paeth_rows_v4_u16;
    bind_palette_u8(low: [u8; 16], high: Option<[u8; 16]>, map: &[u8], output: &mut [u8]) -> u8 => crate::intra::palette_lanes_v4_u8;
    bind_palette_u16(low: [u8; 16], high: Option<[u8; 16]>, map: &[u8], output: &mut [u16]) -> u8 => crate::intra::palette_lanes_v4_u16;
    bind_ist_8x8_sums(pairs: &[[i16; 2 * crate::secondary_transform::IST_8X8_WIDTH]; crate::secondary_transform::IST_8X8_HEIGHT / 2], coefs: &[i32], wide: bool) -> [i32; crate::secondary_transform::IST_8X8_WIDTH] => crate::secondary_transform::ist_8x8_sums_v4;
}
