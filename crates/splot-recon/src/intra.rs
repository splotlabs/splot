// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! DC, palette and prediction-average intra primitives.

use crate::KernelSelection;
use crate::error::len_err;
use crate::intra_dc_math::IntraLaneSample;
use crate::intra_dc_math::{
    fill_dc_rect_into, predict_intra_dc_rect_value_from_sums, validate_dc_edge,
    validate_sample_type,
};
use crate::{BitDepth, ReconError, ReconSample, Result};
#[cfg(target_arch = "x86_64")]
use core::arch::x86_64::{
    __m512i, _mm_cvtsi128_si32, _mm_max_epu8, _mm_srli_si128, _mm256_castsi256_si128,
    _mm256_extracti128_si256, _mm256_max_epu8, _mm512_broadcast_i32x4, _mm512_castsi512_si256,
    _mm512_extracti64x4_epi64, _mm512_max_epu8, _mm512_permutex2var_epi64, _mm512_set_epi64,
    _mm512_setzero_si512, _mm512_shuffle_epi8, _mm512_unpackhi_epi8, _mm512_unpacklo_epi8,
};
use fearless_simd::{Bytes as _, Simd, SimdBase, SimdCombine as _, u8x16, u8x32, u16x8, u16x16};
use splot_core::simd::SimdBackend;

const MIN_RECT_BLOCK_LOG2: u8 = 2;
const MAX_RECT_BLOCK_LOG2: u8 = 6;

/// Rectangular transform-block size supported by intra prediction.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct IntraRectBlockSize {
    log2_width: u8,
    log2_height: u8,
}

impl IntraRectBlockSize {
    /// Creates a rectangular block size from AV2 transform-size log2 dimensions.
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub const fn new(log2_width: u8, log2_height: u8) -> Result<Self> {
        if log2_width < MIN_RECT_BLOCK_LOG2
            || log2_width > MAX_RECT_BLOCK_LOG2
            || log2_height < MIN_RECT_BLOCK_LOG2
            || log2_height > MAX_RECT_BLOCK_LOG2
        {
            return Err(ReconError::InvalidParameter {
                context: "intra block log2 size outside 2..=6",
            });
        }
        Ok(Self {
            log2_width,
            log2_height,
        })
    }

    crate::pub_getters! {
        "Returns `log2(width)`." const fn log2_width(self) -> u8 => self.log2_width;
        "Returns `log2(height)`." const fn log2_height(self) -> u8 => self.log2_height;
        "Returns the block width in samples." const fn width(self) -> usize => 1usize << self.log2_width;
        "Returns the block height in samples." const fn height(self) -> usize => 1usize << self.log2_height;
        "Returns the number of samples in the rectangular block." const fn sample_count(self) -> usize => 1usize << (self.log2_width + self.log2_height);
    }
}

/// Caller-provided edge samples for DC intra prediction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntraDcEdges<'a, T: ReconSample> {
    left: Option<&'a [T]>,
    above: Option<&'a [T]>,
}

impl<'a, T: ReconSample> IntraDcEdges<'a, T> {
    crate::pub_getters! {
        "Creates an edge set from optional left and above edge samples."
        const fn new(left: Option<&'a [T]>, above: Option<&'a [T]>) -> Self => Self { left, above };
        "Creates an edge set with no available neighboring samples."
        const fn none() -> Self => Self::new(None, None);
        "Creates an edge set with only left samples available."
        const fn left(left: &'a [T]) -> Self => Self::new(Some(left), None);
        "Creates an edge set with only above samples available."
        const fn above(above: &'a [T]) -> Self => Self::new(None, Some(above));
        "Creates an edge set with both left and above samples available."
        const fn both(left: &'a [T], above: &'a [T]) -> Self => Self::new(Some(left), Some(above));
        "Returns left edge samples when available."
        const fn left_samples(self) -> Option<&'a [T]> => self.left;
        "Returns above edge samples when available."
        const fn above_samples(self) -> Option<&'a [T]> => self.above;
    }
}

/// Computes the constant sample value for rectangular AV2 §7.13.2.10 DC prediction.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn predict_intra_dc_rect_value<T: ReconSample>(
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    edges: IntraDcEdges<'_, T>,
) -> Result<T> {
    validate_sample_type::<T>(bit_depth)?;
    let left_sum = validate_dc_edge(edges.left, size.height(), bit_depth)?;
    let above_sum = validate_dc_edge(edges.above, size.width(), bit_depth)?;

    predict_intra_dc_rect_value_from_sums(bit_depth, size, left_sum, above_sum)
}

/// Writes rectangular AV2 §7.13.2.10 DC prediction into caller-owned storage.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn predict_intra_dc_rect_into<T: ReconSample>(
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    edges: IntraDcEdges<'_, T>,
    output: &mut [T],
    stride_samples: usize,
) -> Result<()> {
    fill_dc_rect_into(size, output, stride_samples, || {
        predict_intra_dc_rect_value(bit_depth, size, edges)
    })
}

#[cfg(test)]
#[inline]
pub(crate) fn palette_kernel(kernels: KernelSelection, len: usize) -> KernelSelection {
    palette_kernel_for::<u16>(kernels, len)
}

#[inline]
fn palette_kernel_for<P: PaletteSample>(kernels: KernelSelection, len: usize) -> KernelSelection {
    if len >= P::AVX512_MIN_LEN && len.is_multiple_of(64) {
        kernels
    } else {
        KernelSelection::default()
    }
}

#[inline]
fn run_palette<P: PaletteSample>(
    backend: SimdBackend,
    kernels: KernelSelection,
    low: [u8; 16],
    high: Option<[u8; 16]>,
    map: &[u8],
    output: &mut [P],
) -> u8 {
    let selection = palette_kernel_for::<P>(kernels, map.len());
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = selection.avx512_v4() {
        return P::run_palette_v4(v4, low, high, map, output);
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = selection;
    splot_core::with_simd!(backend, simd => palette_lanes(simd, low, high, map, output))
}

/// Writes the § 7.11.4 palette prediction `output`i` = colors[map`i`]` using caller-selected `backend` and `kernels`, returning the largest color index.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn predict_intra_palette_into_with<T: ReconSample>(
    backend: SimdBackend,
    kernels: KernelSelection,
    colors: &[u16; 8],
    map: &[u8],
    output: &mut [T],
) -> Result<u8> {
    if map.len() != output.len() || !map.len().is_multiple_of(16) {
        return Err(len_err(output.len().next_multiple_of(16), map.len()));
    }
    let byte = |shift: u32| -> [u8; 16] {
        core::array::from_fn(|i| colors.get(i).map_or(0, |&color| (color >> shift) as u8))
    };
    let (low, high) = (byte(0), byte(8));
    if let Some(output) = T::u8_slice_mut(output) {
        return Ok(run_palette(backend, kernels, low, None, map, output));
    }
    if let Some(output) = T::u16_slice_mut(output) {
        return Ok(run_palette(backend, kernels, low, Some(high), map, output));
    }
    Err(ReconError::SampleValueUnsupportedStorage {
        sample_type: T::TYPE_NAME,
        value: 0,
        max: 0,
    })
}

pub(crate) trait PaletteSample: Sized {
    const AVX512_MIN_LEN: usize;
    fn store16<S: Simd>(simd: S, low: u8x16<S>, high: Option<u8x16<S>>, out: &mut [Self; 16]);
    fn store32<S: Simd>(simd: S, low: u8x32<S>, high: Option<u8x32<S>>, out: &mut [Self; 32]);
    #[cfg(target_arch = "x86_64")]
    fn run_palette_v4(
        v4: splot_core::simd::Avx512V4,
        low: [u8; 16],
        high: Option<[u8; 16]>,
        map: &[u8],
        output: &mut [Self],
    ) -> u8;
}

impl PaletteSample for u8 {
    const AVX512_MIN_LEN: usize = 2048;

    #[inline]
    fn store16<S: Simd>(_simd: S, low: u8x16<S>, _high: Option<u8x16<S>>, out: &mut [u8; 16]) {
        low.store_slice(out);
    }

    #[inline]
    fn store32<S: Simd>(_simd: S, low: u8x32<S>, _high: Option<u8x32<S>>, out: &mut [u8; 32]) {
        low.store_slice(out);
    }

    #[cfg(target_arch = "x86_64")]
    #[inline]
    fn run_palette_v4(
        v4: splot_core::simd::Avx512V4,
        low: [u8; 16],
        high: Option<[u8; 16]>,
        map: &[u8],
        output: &mut [Self],
    ) -> u8 {
        crate::avx512_v4::palette_u8(v4, low, high, map, output)
    }
}

impl PaletteSample for u16 {
    const AVX512_MIN_LEN: usize = 256;

    #[inline]
    fn store16<S: Simd>(simd: S, low: u8x16<S>, high: Option<u8x16<S>>, out: &mut [u16; 16]) {
        let high = high.unwrap_or(u8x16::splat(simd, 0));
        let (first, second) = out.split_at_mut(8);
        simd.zip_low_u8x16(low, high)
            .bitcast::<u16x8<S>>()
            .store_slice(first);
        simd.zip_high_u8x16(low, high)
            .bitcast::<u16x8<S>>()
            .store_slice(second);
    }

    #[inline]
    fn store32<S: Simd>(simd: S, low: u8x32<S>, high: Option<u8x32<S>>, out: &mut [u16; 32]) {
        let high = high.unwrap_or(u8x32::splat(simd, 0));
        let (first, second) = out.split_at_mut(16);
        simd.zip_low_u8x32(low, high)
            .bitcast::<u16x16<S>>()
            .store_slice(first);
        simd.zip_high_u8x32(low, high)
            .bitcast::<u16x16<S>>()
            .store_slice(second);
    }

    #[cfg(target_arch = "x86_64")]
    #[inline]
    fn run_palette_v4(
        v4: splot_core::simd::Avx512V4,
        low: [u8; 16],
        high: Option<[u8; 16]>,
        map: &[u8],
        output: &mut [Self],
    ) -> u8 {
        crate::avx512_v4::palette_u16(v4, low, high, map, output)
    }
}

#[inline]
fn palette_lanes<S: Simd, P: PaletteSample>(
    simd: S,
    low: [u8; 16],
    high: Option<[u8; 16]>,
    map: &[u8],
    output: &mut [P],
) -> u8 {
    let low16 = u8x16::from_slice(simd, &low);
    let high16 = high.map(|high| u8x16::from_slice(simd, &high));
    let low32 = low16.combine(low16);
    let high32 = high16.map(|h| h.combine(h));
    let (map_chunks, map_rem) = map.as_chunks::<32>();
    let (out_chunks, out_rem) = output.as_chunks_mut::<32>();
    let n = map_chunks.len().min(out_chunks.len());
    let (map_chunks, out_chunks) = (&map_chunks[..n], &mut out_chunks[..n]);
    let mut max32 = u8x32::splat(simd, 0);
    for i in 0..n {
        let indices = u8x32::from_slice(simd, &map_chunks[i]);
        max32 = max32.max(indices);
        P::store32(
            simd,
            simd.swizzle_dyn_within_blocks_u8x32(low32, indices),
            high32.map(|high| simd.swizzle_dyn_within_blocks_u8x32(high, indices)),
            &mut out_chunks[i],
        );
    }
    let (m0, m1) = simd.split_u8x32(max32);
    let mut max16 = m0.max(m1);
    if let (Some(indices), Some(out)) =
        (map_rem.first_chunk::<16>(), out_rem.first_chunk_mut::<16>())
    {
        let indices = u8x16::from_slice(simd, indices);
        max16 = max16.max(indices);
        P::store16(
            simd,
            simd.swizzle_dyn_u8x16(low16, indices),
            high16.map(|high| simd.swizzle_dyn_u8x16(high, indices)),
            out,
        );
    }
    simd.reduce_max_u8x16(max16)
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn reduce_max_u8x64_v4(v: __m512i) -> u8 {
    let v256 = _mm256_max_epu8(_mm512_castsi512_si256(v), _mm512_extracti64x4_epi64::<1>(v));
    let v128 = _mm_max_epu8(
        _mm256_castsi256_si128(v256),
        _mm256_extracti128_si256::<1>(v256),
    );
    let v128 = _mm_max_epu8(v128, _mm_srli_si128::<8>(v128));
    let v128 = _mm_max_epu8(v128, _mm_srli_si128::<4>(v128));
    let v128 = _mm_max_epu8(v128, _mm_srli_si128::<2>(v128));
    let v128 = _mm_max_epu8(v128, _mm_srli_si128::<1>(v128));
    _mm_cvtsi128_si32(v128) as u8
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn palette_lanes_v4_u8(
    low: [u8; 16],
    _high: Option<[u8; 16]>,
    map: &[u8],
    output: &mut [u8],
) -> u8 {
    let low = _mm512_broadcast_i32x4(crate::avx512_v4::load_u8x16(&low));
    let mut max = _mm512_setzero_si512();
    let map_chunks = map.as_chunks::<64>().0;
    let out_chunks = output.as_chunks_mut::<64>().0;
    let n = map_chunks.len().min(out_chunks.len());
    let (map_chunks, out_chunks) = (&map_chunks[..n], &mut out_chunks[..n]);
    for i in 0..n {
        let idx = crate::avx512_v4::load_u8x64(&map_chunks[i]);
        max = _mm512_max_epu8(max, idx);
        crate::avx512_v4::store_u8x64(&mut out_chunks[i], _mm512_shuffle_epi8(low, idx));
    }
    reduce_max_u8x64_v4(max)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn palette_lanes_v4_u16(
    low: [u8; 16],
    high: Option<[u8; 16]>,
    map: &[u8],
    output: &mut [u16],
) -> u8 {
    let low = _mm512_broadcast_i32x4(crate::avx512_v4::load_u8x16(&low));
    let high = match high {
        Some(bytes) => _mm512_broadcast_i32x4(crate::avx512_v4::load_u8x16(&bytes)),
        None => _mm512_setzero_si512(),
    };
    let perm0 = _mm512_set_epi64(11, 10, 3, 2, 9, 8, 1, 0);
    let perm1 = _mm512_set_epi64(15, 14, 7, 6, 13, 12, 5, 4);
    let mut max = _mm512_setzero_si512();
    let map_chunks = map.as_chunks::<64>().0;
    let out_chunks = output.as_chunks_mut::<64>().0;
    let n = map_chunks.len().min(out_chunks.len());
    let (map_chunks, out_chunks) = (&map_chunks[..n], &mut out_chunks[..n]);
    for i in 0..n {
        let idx = crate::avx512_v4::load_u8x64(&map_chunks[i]);
        max = _mm512_max_epu8(max, idx);
        let lo = _mm512_shuffle_epi8(low, idx);
        let hi = _mm512_shuffle_epi8(high, idx);
        let u_lo = _mm512_unpacklo_epi8(lo, hi);
        let u_hi = _mm512_unpackhi_epi8(lo, hi);
        let out_pair = out_chunks[i].as_chunks_mut::<32>().0;
        crate::avx512_v4::store_u16x32(
            &mut out_pair[0],
            _mm512_permutex2var_epi64(u_lo, perm0, u_hi),
        );
        crate::avx512_v4::store_u16x32(
            &mut out_pair[1],
            _mm512_permutex2var_epi64(u_lo, perm1, u_hi),
        );
    }
    reduce_max_u8x64_v4(max)
}

/// Replaces `size` in strided `primary` with `(primary + secondary + 1) >> 1` using `backend`.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn average_intra_predictions_strided_with<T: ReconSample>(
    backend: SimdBackend,
    size: IntraRectBlockSize,
    primary: &mut [T],
    primary_stride: usize,
    secondary: &[T],
) -> Result<()> {
    let required = crate::intra_dc_math::validate_output_shape(
        size,
        primary.len(),
        primary_stride,
        "intra prediction primary buffer length",
    )?;
    let (width, count) = (size.width(), size.sample_count());
    if secondary.len() != count {
        return Err(len_err(count, secondary.len()));
    }
    if primary_stride == width {
        return average_intra_predictions_with(backend, &mut primary[..count], secondary);
    }
    let primary = &mut primary[..required];
    if let (Some(p), Some(s)) = (T::u8_slice_mut(primary), T::u8_slice(secondary)) {
        splot_core::with_simd!(backend, simd => for_each_strided_16(simd, width, p, primary_stride, s, |_, _, a, b| (a + b + 1) >> 1));
    } else if let (Some(p), Some(s)) = (T::u16_slice_mut(primary), T::u16_slice(secondary)) {
        splot_core::with_simd!(backend, simd => for_each_strided_16(simd, width, p, primary_stride, s, |_, _, a, b| (a + b + 1) >> 1));
    }
    Ok(())
}

#[expect(clippy::inline_always)]
#[inline(always)]
pub(crate) fn for_each_strided_16<S: Simd, P: IntraLaneSample>(
    simd: S,
    width: usize,
    primary: &mut [P],
    primary_stride: usize,
    secondary: &[P],
    mut f: impl FnMut(usize, usize, u16x16<S>, u16x16<S>) -> u16x16<S>,
) {
    if width >= 16 {
        for (row, (prow, srow)) in primary
            .chunks_mut(primary_stride)
            .zip(secondary.chunks_exact(width))
            .enumerate()
        {
            for (col_idx, (t, s)) in prow[..width]
                .as_chunks_mut::<16>()
                .0
                .iter_mut()
                .zip(srow.as_chunks::<16>().0)
                .enumerate()
            {
                let out = f(row, col_idx * 16, P::load16(simd, t), P::load16(simd, s));
                P::store16(simd, out, t);
            }
        }
        return;
    }
    let mut prows = primary.chunks_mut(primary_stride);
    if width == 8 {
        for (pair_idx, s) in secondary.as_chunks::<16>().0.iter().enumerate() {
            if let (Some(r0), Some(r1)) = (prows.next(), prows.next())
                && let (Some(c0), Some(c1)) = (r0.first_chunk_mut::<8>(), r1.first_chunk_mut::<8>())
            {
                let a = simd.combine_u16x8(P::load8(simd, c0), P::load8(simd, c1));
                let (o0, o1) = simd.split_u16x16(f(pair_idx * 2, 0, a, P::load16(simd, s)));
                P::store8(simd, o0, c0);
                P::store8(simd, o1, c1);
            }
        }
        return;
    }
    let mut packed = [P::from_lane(0); 16];
    for (quad_idx, s) in secondary.as_chunks::<16>().0.iter().enumerate() {
        if let [Some(r0), Some(r1), Some(r2), Some(r3)] =
            [prows.next(), prows.next(), prows.next(), prows.next()]
            && let [Some(c0), Some(c1), Some(c2), Some(c3)] =
                [r0, r1, r2, r3].map(|r| r.first_chunk_mut::<4>())
            && let Some(dst) = packed.as_chunks_mut::<4>().0.first_chunk_mut::<4>()
        {
            *dst = [*c0, *c1, *c2, *c3];
            let out = f(
                quad_idx * 4,
                0,
                P::load16(simd, &packed),
                P::load16(simd, s),
            );
            P::store16(simd, out, &mut packed);
            let src = packed.as_chunks::<4>().0;
            (*c0, *c1, *c2, *c3) = (src[0], src[1], src[2], src[3]);
        }
    }
}

/// Replaces `primary` with the rounded average `(primary + secondary + 1) >> 1` of two predictions of the same length, a multiple of 16, using `backend`.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn average_intra_predictions_with<T: ReconSample>(
    backend: SimdBackend,
    primary: &mut [T],
    secondary: &[T],
) -> Result<()> {
    average_intra_predictions_with_kernels(backend, KernelSelection::default(), primary, secondary)
}

/// Replaces `primary` with the rounded average `(primary + secondary + 1) >> 1` using `backend` and `kernels`.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn average_intra_predictions_with_kernels<T: ReconSample>(
    backend: SimdBackend,
    kernels: KernelSelection,
    primary: &mut [T],
    secondary: &[T],
) -> Result<()> {
    if primary.len() != secondary.len() || !primary.len().is_multiple_of(16) {
        return Err(len_err(primary.len(), secondary.len()));
    }
    if let (Some(primary), Some(secondary)) = (T::u8_slice_mut(primary), T::u8_slice(secondary)) {
        #[cfg(target_arch = "x86_64")]
        if let Some(v4) = kernels.avx512_v4()
            && primary.len() >= 1024
        {
            crate::avx512_v4::average_u8(v4, primary, secondary);
            return Ok(());
        }
        #[cfg(not(target_arch = "x86_64"))]
        let _ = kernels;
        #[cfg(target_arch = "x86_64")]
        if let Some(token) = backend.avx2_token() {
            average_u8_avx2(token, primary, secondary);
            return Ok(());
        }
        splot_core::with_simd!(backend, simd => average_lanes(simd, primary, secondary));
    } else if let (Some(primary), Some(secondary)) =
        (T::u16_slice_mut(primary), T::u16_slice(secondary))
    {
        #[cfg(target_arch = "x86_64")]
        if let Some(v4) = kernels.avx512_v4()
            && primary.len() >= 512
        {
            crate::avx512_v4::average_u16(v4, primary, secondary);
            return Ok(());
        }
        #[cfg(not(target_arch = "x86_64"))]
        let _ = kernels;
        #[cfg(target_arch = "x86_64")]
        if let Some(token) = backend.avx2_token() {
            average_u16_avx2(token, primary, secondary);
            return Ok(());
        }
        splot_core::with_simd!(backend, simd => average_lanes(simd, primary, secondary));
    }
    Ok(())
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn average_v4<const IS_U8: bool>(p8: &mut [u8], s8: &[u8], p16: &mut [u16], s16: &[u16]) {
    use core::arch::x86_64::{
        _mm_avg_epu8, _mm256_avg_epu8, _mm256_avg_epu16, _mm512_avg_epu8, _mm512_avg_epu16,
    };
    let len = if IS_U8 {
        p8.len().min(s8.len())
    } else {
        p16.len().min(s16.len())
    };
    let stride64 = if IS_U8 { 64 } else { 32 };
    let stride32 = if IS_U8 { 32 } else { 16 };
    let mut at = 0;
    while at + stride64 <= len {
        if IS_U8 {
            let (Some(d), Some(s)) = (
                p8[at..].first_chunk_mut::<64>(),
                s8[at..].first_chunk::<64>(),
            ) else {
                break;
            };
            crate::avx512_v4::store_u8x64(
                d,
                _mm512_avg_epu8(
                    crate::avx512_v4::load_u8x64(d),
                    crate::avx512_v4::load_u8x64(s),
                ),
            );
        } else {
            let (Some(d), Some(s)) = (
                p16[at..].first_chunk_mut::<32>(),
                s16[at..].first_chunk::<32>(),
            ) else {
                break;
            };
            crate::avx512_v4::store_u16x32(
                d,
                _mm512_avg_epu16(
                    crate::avx512_v4::load_u16x32(d),
                    crate::avx512_v4::load_u16x32(s),
                ),
            );
        }
        at += stride64;
    }
    if at + stride32 <= len {
        if IS_U8 {
            if let (Some(d), Some(s)) = (
                p8[at..].first_chunk_mut::<32>(),
                s8[at..].first_chunk::<32>(),
            ) {
                crate::avx512_v4::store_u8x32(
                    d,
                    _mm256_avg_epu8(
                        crate::avx512_v4::load_u8x32(d),
                        crate::avx512_v4::load_u8x32(s),
                    ),
                );
            }
        } else if let (Some(d), Some(s)) = (
            p16[at..].first_chunk_mut::<16>(),
            s16[at..].first_chunk::<16>(),
        ) {
            crate::avx512_v4::store_u16x16(
                d,
                _mm256_avg_epu16(
                    crate::avx512_v4::load_u16x16(d),
                    crate::avx512_v4::load_u16x16(s),
                ),
            );
        }
        at += stride32;
    }
    if IS_U8
        && at + 16 <= len
        && let (Some(d), Some(s)) = (
            p8[at..].first_chunk_mut::<16>(),
            s8[at..].first_chunk::<16>(),
        )
    {
        crate::avx512_v4::store_u8x16(
            d,
            _mm_avg_epu8(
                crate::avx512_v4::load_u8x16(d),
                crate::avx512_v4::load_u8x16(s),
            ),
        );
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn average_u8_v4(primary: &mut [u8], secondary: &[u8]) {
    average_v4::<true>(primary, secondary, &mut [], &[]);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn average_u16_v4(primary: &mut [u16], secondary: &[u16]) {
    average_v4::<false>(&mut [], &[], primary, secondary);
}

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    #[inline]
    fn average_u8_avx2(token: Avx2, primary: &mut [u8], secondary: &[u8]) {
        use core::arch::x86_64::{_mm_avg_epu8, _mm256_avg_epu8};
        use fearless_simd::SimdFrom;
        let (p32, pr) = primary.as_chunks_mut::<32>();
        let (s32, sr) = secondary.as_chunks::<32>();
        for i in 0..p32.len().min(s32.len()) {
            let a = u8x32::from_slice(token, &p32[i]).into();
            let b = u8x32::from_slice(token, &s32[i]).into();
            u8x32::simd_from(token, _mm256_avg_epu8(a, b)).store_array(&mut p32[i]);
        }
        let (p16, _) = pr.as_chunks_mut::<16>();
        let (s16, _) = sr.as_chunks::<16>();
        if let (Some(dst), Some(src)) = (p16.first_mut(), s16.first()) {
            let a = u8x16::from_slice(token, dst).into();
            let b = u8x16::from_slice(token, src).into();
            u8x16::simd_from(token, _mm_avg_epu8(a, b)).store_array(dst);
        }
    }
);

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    #[inline]
    fn average_u16_avx2(token: Avx2, primary: &mut [u16], secondary: &[u16]) {
        use core::arch::x86_64::_mm256_avg_epu16;
        use fearless_simd::SimdFrom;
        let (p16, _) = primary.as_chunks_mut::<16>();
        let (s16, _) = secondary.as_chunks::<16>();
        for i in 0..p16.len().min(s16.len()) {
            let a = u16x16::from_slice(token, &p16[i]).into();
            let b = u16x16::from_slice(token, &s16[i]).into();
            u16x16::simd_from(token, _mm256_avg_epu16(a, b)).store_array(&mut p16[i]);
        }
    }
);

#[inline]
fn average_lanes<S: Simd, P: IntraLaneSample>(simd: S, primary: &mut [P], secondary: &[P]) {
    for (a, b) in primary
        .as_chunks_mut::<16>()
        .0
        .iter_mut()
        .zip(secondary.as_chunks::<16>().0)
    {
        let sum = P::load16(simd, a) + P::load16(simd, b) + 1;
        P::store16(simd, sum >> 1, a);
    }
}

#[cfg(test)]
#[cfg(target_arch = "x86_64")]
#[path = "intra_wide_tests.rs"]
mod wide_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use BitDepth::{Eight as B8, Ten as B10};
    use IntraDcEdges as DcE;
    use average_intra_predictions_strided_with as avg_strided;
    use average_intra_predictions_with as avg_pred;
    use predict_intra_dc_rect_into as dc_into;
    use predict_intra_dc_rect_value as dc_val;
    use predict_intra_palette_into_with as pal;

    fn rs(lw: u8, lh: u8) -> IntraRectBlockSize {
        IntraRectBlockSize::new(lw, lh).unwrap()
    }

    #[test]
    fn block_sizes_and_dc_predictions_cover_shapes_edges_and_errors() {
        let (be, sel) = (crate::test_backend(), KernelSelection::default());
        let colors = [3u16, 1000, 77, 512, 9, 1023, 0, 600];
        let ncolors = colors.map(|cv| cv >> 2);
        for len in [16usize, 64, 256, 512, 528, 1024, 1040, 1056, 1072] {
            for pat in 0..4u8 {
                let map: Vec<u8> = (0..len)
                    .map(|i| match pat {
                        0 => 0,
                        1 => 5,
                        2 => 5 * u8::from(!i.is_multiple_of(2)),
                        _ => ((i * 5 + i / 7) % 6) as u8,
                    })
                    .collect();
                let (mut w16, mut n8) = (vec![0u16; len], vec![0u8; len]);
                assert_eq!(
                    pal(be, sel, &colors, &map, &mut w16).unwrap(),
                    if pat == 0 { 0 } else { 5 }
                );
                pal(be, sel, &ncolors, &map, &mut n8).unwrap();
                assert!(
                    w16.iter()
                        .zip(&map)
                        .all(|(&v, &i)| v == colors[usize::from(i)])
                );
                assert!(
                    n8.iter()
                        .zip(&map)
                        .all(|(&v, &i)| u16::from(v) == ncolors[usize::from(i)])
                );
                let oth: Vec<u16> = (0..len)
                    .map(|i| match pat {
                        0 => 0,
                        1 => 1023,
                        2 => 1023 * u16::from(i.is_multiple_of(2)),
                        _ => (i * 31 % 1024) as u16,
                    })
                    .collect();
                let o8: Vec<u8> = oth.iter().map(|&v| (v >> 2) as u8).collect();
                let want: Vec<u16> = w16
                    .iter()
                    .zip(&oth)
                    .map(|(&a, &b)| (a + b + 1) >> 1)
                    .collect();
                let want8: Vec<u8> = n8
                    .iter()
                    .zip(&o8)
                    .map(|(&a, &b)| ((u16::from(a) + u16::from(b) + 1) >> 1) as u8)
                    .collect();
                #[cfg(target_arch = "x86_64")]
                let (mut w16_512, mut n8_512) = (w16.clone(), n8.clone());
                avg_pred(be, &mut w16, &oth).unwrap();
                avg_pred(be, &mut n8, &o8).unwrap();
                assert_eq!((&w16, &n8), (&want, &want8));
                #[cfg(target_arch = "x86_64")]
                if crate::wide_kernels::test_support::native_avx512().is_some() {
                    let resolved =
                        splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Avx512)
                            .expect("avx512 host");
                    let k512 = KernelSelection::of(resolved);
                    average_intra_predictions_with_kernels(be, k512, &mut w16_512, &oth).unwrap();
                    average_intra_predictions_with_kernels(be, k512, &mut n8_512, &o8).unwrap();
                    assert_eq!((w16_512, n8_512), (want, want8));
                }
            }
        }
        assert!(pal(be, sel, &colors, &[0; 15], &mut [0u16; 15]).is_err());
        assert_eq!(
            (
                rs(2, 2).sample_count(),
                rs(6, 6).sample_count(),
                rs(6, 2).sample_count()
            ),
            (16, 4096, 256)
        );
        assert!(
            [(1, 1), (7, 7), (1, 2), (2, 7)]
                .into_iter()
                .all(|(w, h)| IntraRectBlockSize::new(w, h).is_err())
        );
        let mut out = [99u8; 48];
        dc_into(
            B8,
            rs(2, 3),
            DcE::left(&[1, 2, 3, 4, 5, 6, 7, 8]),
            &mut out,
            6,
        )
        .unwrap();
        assert!(out.chunks_exact(6).all(|r| r == [5, 5, 5, 5, 99, 99]));
        assert_eq!(dc_val::<u8>(B8, rs(2, 2), DcE::none()).unwrap(), 128);
        assert_eq!(dc_val::<u16>(B10, rs(2, 3), DcE::none()).unwrap(), 512);
        assert_eq!(
            dc_val(
                B8,
                rs(2, 2),
                DcE::both(&[10u8, 20, 30, 40], &[50, 60, 70, 80])
            )
            .unwrap(),
            45
        );
        assert_eq!(
            dc_val(B10, rs(2, 3), DcE::above(&[100u16, 101, 102, 103])).unwrap(),
            102
        );
        assert!(dc_val(B8, rs(2, 2), DcE::left(&[1u8; 3])).is_err());
        assert!(dc_val(B10, rs(2, 2), DcE::left(&[1u8; 4])).is_err());
        assert!(dc_val(B8, rs(2, 2), DcE::left(&[256u16, 2, 3, 4])).is_err());
        let mut short = [0u8; 15];
        assert!(dc_into(B8, rs(2, 2), DcE::left(&[1; 4]), &mut short, 3).is_err());
        assert!(dc_into(B8, rs(2, 2), DcE::left(&[1; 4]), &mut short, 4).is_err());
        assert!(dc_into(B8, rs(2, 2), DcE::left(&[1u8; 4]), &mut [], usize::MAX).is_err());
        for (lw, lh) in [(2, 2), (2, 3), (3, 2), (3, 3), (4, 4), (5, 3), (6, 2)] {
            let (sz, st) = (rs(lw, lh), (1usize << lw) + 5);
            let (w, h, n) = (sz.width(), sz.height(), sz.sample_count());
            for pat in 0..4u8 {
                let mk = |sh: usize| -> Vec<u16> {
                    (0..n)
                        .map(|i| match pat {
                            0 => 0,
                            1 => 1023,
                            2 => 1023 * u16::from((i + sh).is_multiple_of(2)),
                            _ => ((i * 73 + sh * 19) % 1024) as u16,
                        })
                        .collect()
                };
                let (p16, s16) = (mk(0), mk(1));
                let mut g16: Vec<u16> = (0..(h - 1) * st + w)
                    .map(|i| {
                        if i % st < w {
                            p16[i / st * w + i % st]
                        } else {
                            777
                        }
                    })
                    .collect();
                avg_strided(be, sz, &mut g16, st, &s16).unwrap();
                let (p8, s8): (Vec<u8>, Vec<u8>) = (
                    p16.iter().map(|&v| (v >> 2) as u8).collect(),
                    s16.iter().map(|&v| (v >> 2) as u8).collect(),
                );
                let mut g8: Vec<u8> = g16
                    .iter()
                    .enumerate()
                    .map(|(i, _)| {
                        if i % st < w {
                            p8[i / st * w + i % st]
                        } else {
                            99
                        }
                    })
                    .collect();
                avg_strided(be, sz, &mut g8, st, &s8).unwrap();
                assert!((0..h).all(|r| {
                    (0..w).all(|c| {
                        g16[r * st + c] == (p16[r * w + c] + s16[r * w + c] + 1) >> 1
                            && g8[r * st + c]
                                == ((u16::from(p8[r * w + c]) + u16::from(s8[r * w + c]) + 1) >> 1)
                                    as u8
                    }) && (r + 1 == h
                        || (g16[r * st + w..(r + 1) * st].iter().all(|&v| v == 777)
                            && g8[r * st + w..(r + 1) * st].iter().all(|&v| v == 99)))
                }));
            }
        }
        assert!(avg_strided(be, rs(2, 2), &mut [0u8; 16], 3, &[0u8; 16]).is_err());
        assert!(avg_strided(be, rs(2, 2), &mut [0u8; 20], 6, &[0u8; 16]).is_err());
        assert!(avg_strided(be, rs(2, 2), &mut [0u8; 24], 6, &[0u8; 15]).is_err());
    }
}

#[cfg(test)]
#[path = "intra_public_tests.rs"]
mod public_prediction;
