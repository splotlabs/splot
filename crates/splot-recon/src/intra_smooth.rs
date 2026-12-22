// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Smooth intra prediction primitive.

use fearless_simd::{Simd, SimdBase, u8x16, u8x32, u16x8, u16x16};
use splot_core::simd::SimdBackend;

use crate::intra_dc_math::{
    IntraLaneSample, validate_intra_edge_samples, validate_output_shape, validate_sample_type,
};
#[cfg(test)]
use crate::math::round2_i32;
use crate::wide_kernels::KernelSelection;
use crate::{
    BitDepth, CurrentFrameWorkspace, IntraRectBlockSize, PlaneId, ReconError, ReconSample, Result,
};

#[cfg(target_arch = "x86_64")]
pub(crate) mod avx512;

const BLEND_WEIGHT_MAX: i32 = 32;

const MAX_SMOOTH_SIDE: usize = 64;

/// Smooth intra prediction mode.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum IntraSmoothMode {
    /// AV2 `SMOOTH_PRED`.
    Smooth,
    /// AV2 `SMOOTH_V_PRED`.
    SmoothVertical,
    /// AV2 `SMOOTH_H_PRED`.
    SmoothHorizontal,
}

/// Caller-provided prepared edge samples for AV2 §7.13.2.13 smooth prediction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntraSmoothEdges<'a, T: ReconSample> {
    left: &'a [T],
    above: &'a [T],
}

impl<'a, T: ReconSample> IntraSmoothEdges<'a, T> {
    crate::pub_getters! {
        "Creates a prepared smooth edge set."
        const fn new(left: &'a [T], above: &'a [T]) -> Self => Self { left, above };
        "Returns prepared left edge samples, including `LeftCol[h]`."
        const fn left_samples(self) -> &'a [T] => self.left;
        "Returns prepared above edge samples, including `AboveRow[w]`."
        const fn above_samples(self) -> &'a [T] => self.above;
    }
}

/// Writes rectangular AV2 §7.13.2.13 smooth prediction into caller storage using caller-selected `backend`.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn predict_intra_smooth_rect_into_with<T: ReconSample>(
    backend: SimdBackend,
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    mode: IntraSmoothMode,
    edges: IntraSmoothEdges<'_, T>,
    output: &mut [T],
    stride_samples: usize,
) -> Result<()> {
    predict_intra_smooth_rect_into_with_kernels(
        backend,
        KernelSelection::default(),
        bit_depth,
        size,
        mode,
        edges,
        output,
        stride_samples,
    )
}

/// Writes rectangular AV2 §7.13.2.13 smooth prediction into caller storage using `backend` and `kernels`.
#[expect(clippy::too_many_arguments)]
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn predict_intra_smooth_rect_into_with_kernels<T: ReconSample>(
    backend: SimdBackend,
    kernels: KernelSelection,
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    mode: IntraSmoothMode,
    edges: IntraSmoothEdges<'_, T>,
    output: &mut [T],
    stride_samples: usize,
) -> Result<()> {
    validate_sample_type::<T>(bit_depth)?;
    validate_intra_edge_samples(edges.left, size.height() + 1, bit_depth)?;
    validate_intra_edge_samples(edges.above, size.width() + 1, bit_depth)?;
    validate_output_shape(
        size,
        output.len(),
        stride_samples,
        "smooth intra prediction output buffer length",
    )?;

    debug_assert!(bit_depth.max_sample() <= MAX_LANE_SAMPLE);
    let mut lanes = [T::default(); LANE_LEN];
    let (left, above) = (edges.left_samples(), edges.above_samples());
    lanes[..size.height()].copy_from_slice(&left[..size.height()]); // splot-copy-ok: smooth left lanes
    let corners = [above[size.width()], left[size.height()]];
    predict_edges(
        backend,
        kernels,
        size,
        mode,
        &lanes,
        above,
        corners,
        output,
        stride_samples,
    );
    Ok(())
}

const MAX_LANE_SAMPLE: u16 = 1023;
pub(crate) const LANE_LEN: usize = MAX_SMOOTH_SIDE + 16;

const fn row_index(width: usize) -> [u8; 32] {
    let mut index = [0u8; 32];
    let mut byte = 0;
    while byte < 32 {
        index[byte] = (2 * (byte / 2 / width) + byte % 2) as u8;
        byte += 1;
    }
    index
}

const ROW_INDEX_4: [u8; 32] = row_index(4);
const ROW_INDEX_8: [u8; 32] = row_index(8);

static FAR: [[u16; LANE_LEN]; 5] = side_table(true, 0);
static NEAR: [[u16; LANE_LEN]; 5] = side_table(false, 0);

static BLEND: [[[u16; LANE_LEN]; 5]; 3] = blend_table(0);

#[cfg(target_arch = "x86_64")]
static MULHRS_FAR: [[u16; LANE_LEN]; 5] = side_table(true, 13);
#[cfg(target_arch = "x86_64")]
static MULHRS_BLEND: [[[u16; LANE_LEN]; 5]; 3] = blend_table(9);

const fn blend_table(fractional_bits: u32) -> [[[u16; LANE_LEN]; 5]; 3] {
    let mut table = [[[0u16; LANE_LEN]; 5]; 3];
    let mut idx = 0;
    while idx < 3 * 5 * LANE_LEN {
        let (scale, rem) = (idx / (5 * LANE_LEN), idx % (5 * LANE_LEN));
        let (k, j) = (rem / LANE_LEN, rem % LANE_LEN);
        let shift = ((j % (4 << k)) << 1) >> scale;
        let weight = (BLEND_WEIGHT_MAX >> if shift < 6 { shift } else { 6 }) as u16;
        table[scale][k][j] = weight << fractional_bits;
        idx += 1;
    }
    table
}

const fn side_table(far: bool, fractional_bits: usize) -> [[u16; LANE_LEN]; 5] {
    let mut table = [[0u16; LANE_LEN]; 5];
    let mut idx = 0;
    while idx < 5 * LANE_LEN {
        let (k, j) = (idx / LANE_LEN, idx % LANE_LEN);
        let n = 4 << k;
        let weight = (if far { n - 1 - j % n } else { j % n + 1 }) as u16;
        table[k][j] = weight << fractional_bits.saturating_sub(k);
        idx += 1;
    }
    table
}

type SmoothTables = [[&'static [u16; LANE_LEN]; 3]; 2];
static SMOOTH_TABLES: [[SmoothTables; 5]; 5] = shape_tables(&FAR, &BLEND);
#[cfg(target_arch = "x86_64")]
static MULHRS_TABLES: [[SmoothTables; 5]; 5] = shape_tables(&MULHRS_FAR, &MULHRS_BLEND);

const fn shape_tables(
    far: &'static [[u16; LANE_LEN]; 5],
    blend: &'static [[[u16; LANE_LEN]; 5]; 3],
) -> [[SmoothTables; 5]; 5] {
    let mut tables = [[[[&far[0]; 3]; 2]; 5]; 5];
    let mut idx = 0;
    while idx < 25 {
        let (kw, kh) = (idx / 5, idx % 5);
        let scale = (kw + kh + 2) >> 2;
        tables[kw][kh] = [
            [&far[kw], &NEAR[kw], &blend[scale][kw]],
            [&far[kh], &NEAR[kh], &blend[scale][kh]],
        ];
        idx += 1;
    }
    tables
}

#[inline]
fn smooth_tables(size: IntraRectBlockSize, tables: &[[SmoothTables; 5]; 5]) -> SmoothTables {
    let k = |log2: u8| usize::from(log2 - 2).min(4);
    tables[k(size.log2_width())][k(size.log2_height())]
}

/// One § 7.13.2.13 block predicted in place from the frame, with the § 7.13.2.1 availability of its edges.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntraSmoothFrameRequest {
    /// Block size.
    pub size: IntraRectBlockSize,
    /// Smooth variant.
    pub mode: IntraSmoothMode,
    /// Whether the above row is available.
    pub above: bool,
    /// Whether the left column is available.
    pub left: bool,
    /// Whether `AboveRow`w` may read the above-right sample (`numPx4AboveRight > 0`).
    pub above_right: bool,
    /// Whether `LeftCol`h` may read the below-left sample (`numPx4BelowLeft > 0`).
    pub below_left: bool,
    /// Active bit depth.
    pub bit_depth: BitDepth,
}

impl<T: ReconSample> CurrentFrameWorkspace<T> {
    /// Writes the § 7.13.2.13 prediction of one block in place using `backend`, reading its edges straight from the frame.
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub fn predict_intra_smooth_in_frame_with(
        &mut self,
        backend: SimdBackend,
        plane: PlaneId,
        x: usize,
        y: usize,
        request: IntraSmoothFrameRequest,
    ) -> Result<bool> {
        validate_sample_type::<T>(request.bit_depth)?;
        let kernels = self.kernels();
        let predicted = self.with_intra_block_frame(plane, x, y, request.size, |frame| {
            let (mut left, height) = ([T::default(); LANE_LEN], request.size.height());
            let left_len = if request.left {
                frame.left_column(&mut left[..height + usize::from(request.below_left)])
            } else {
                0
            };
            let (above, output, stride) = frame.above_row_and_target();
            let above = if request.above { above } else { &[] };
            let width = request.size.width();
            if above.len() >= width {
                if !prepare_left(&mut left, left_len, height, request.below_left) {
                    left[..=height].fill(above[0]);
                }
                let right = if request.above_right && above.len() > width {
                    above[width]
                } else {
                    above[width - 1]
                };
                predict_edges(
                    backend,
                    kernels,
                    request.size,
                    request.mode,
                    &left,
                    above,
                    [right, left[height]],
                    output,
                    stride,
                );
            } else {
                predict_smooth_fallback(
                    backend, kernels, request, &mut left, left_len, output, stride,
                );
            }
            Ok::<_, ReconError>(())
        })?;
        Ok(predicted.is_some())
    }
}

fn prepare_left<T: Copy>(
    left: &mut [T; LANE_LEN],
    left_len: usize,
    height: usize,
    below_left: bool,
) -> bool {
    let have_left = left_len >= height;
    if have_left && (left_len == height || !below_left) {
        left[height] = left[height - 1];
    }
    have_left
}

#[cold]
#[inline(never)]
fn predict_smooth_fallback<T: ReconSample>(
    backend: SimdBackend,
    kernels: KernelSelection,
    request: IntraSmoothFrameRequest,
    left: &mut [T; LANE_LEN],
    left_len: usize,
    output: &mut [T],
    stride: usize,
) {
    let height = request.size.height();
    let half = 1u16 << (request.bit_depth.bits() - 1);
    let fallback = |value: u16| T::try_from_u16(value).unwrap_or_default();
    let sample = if prepare_left(left, left_len, height, request.below_left) {
        left[0]
    } else {
        left[..=height].fill(fallback(half + 1));
        fallback(half - 1)
    };
    let fill = [sample; MAX_SMOOTH_SIDE];
    predict_edges(
        backend,
        kernels,
        request.size,
        request.mode,
        left,
        &fill,
        [sample, left[height]],
        output,
        stride,
    );
}

#[expect(clippy::too_many_arguments)]
#[expect(clippy::inline_always)]
#[inline(always)]
fn predict_edges<T: ReconSample>(
    backend: SimdBackend,
    kernels: KernelSelection,
    size: IntraRectBlockSize,
    mode: IntraSmoothMode,
    left: &[T; LANE_LEN],
    above: &[T],
    [right, bottom]: [T; 2],
    output: &mut [T],
    stride: usize,
) {
    if let (Some(left), Some(above), Some(output)) = (
        T::u8_slice(left).and_then(|left| <&[u8; LANE_LEN]>::try_from(left).ok()),
        T::u8_slice(above),
        T::u8_slice_mut(output),
    ) {
        let block = SmoothBlockU8 {
            size,
            mode,
            corners: [right, bottom].map(|sample| sample.to_u16() as u8),
        };
        predict_smooth_u8(backend, block, left, above, output, stride);
    } else if let (Some(left), Some(above), Some(output)) = (
        T::u16_slice(left),
        T::u16_slice(above),
        T::u16_slice_mut(output),
    ) {
        predict_smooth_lanes(
            backend,
            kernels,
            size,
            mode,
            left,
            above,
            [right.to_u16(), bottom.to_u16()],
            output,
            stride,
        );
    }
}

fn above_lanes<T: Copy>(above: &[T], width: usize, lanes: &mut [T; LANE_LEN]) {
    fn repeat<T: Copy, const N: usize>(row: &[T], lanes: &mut [T]) {
        if let Some(row) = row.first_chunk::<N>() {
            for lane in lanes.as_chunks_mut::<N>().0 {
                *lane = *row;
            }
        }
    }
    match width {
        4 => repeat::<T, 4>(above, &mut lanes[..16]),
        8 => repeat::<T, 8>(above, &mut lanes[..16]),
        _ => {
            if let Some(row) = above.get(..width.min(LANE_LEN)) {
                lanes[..row.len()].copy_from_slice(row); // splot-copy-ok: smooth above lanes
            }
        }
    }
}

#[expect(clippy::too_many_arguments)]
#[inline(never)]
fn predict_smooth_lanes(
    backend: SimdBackend,
    kernels: KernelSelection,
    size: IntraRectBlockSize,
    mode: IntraSmoothMode,
    left: &[u16],
    above: &[u16],
    corners: [u16; 2],
    output: &mut [u16],
    stride: usize,
) {
    let Ok(left) = <&[u16; LANE_LEN]>::try_from(left) else {
        return;
    };
    #[cfg(target_arch = "x86_64")]
    if let Some(above_slice) = above.get(..size.width()) {
        if let Some(v4) = kernels.avx512_v4()
            && size.width() >= 32
        {
            crate::avx512_v4::smooth_u16(
                v4,
                size,
                mode,
                corners,
                left,
                above_slice,
                output,
                stride,
            );
            return;
        }
        if let Some(token) = backend.avx2_token() {
            smooth_u16_avx2(
                token,
                size,
                mode,
                corners,
                left,
                above_slice,
                (output, stride),
            );
            return;
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = kernels;
    let mut top = [0; LANE_LEN];
    above_lanes(above, size.width(), &mut top);
    splot_core::with_simd!(backend, simd => {
        smooth_lanes(simd, size, mode, [left, &top], corners, output, stride);
    });
}

#[inline]
fn smooth_lanes<S: Simd, P: IntraLaneSample>(
    simd: S,
    size: IntraRectBlockSize,
    mode: IntraSmoothMode,
    [left, above]: [&[u16; LANE_LEN]; 2],
    [right, bottom]: [u16; 2],
    output: &mut [P],
    stride: usize,
) {
    splot_core::in_scope!(simd, {
        let (width, height) = (size.width(), size.height());
        let (log2_width, log2_height) =
            (u32::from(size.log2_width()), u32::from(size.log2_height()));
        let [[h_far, h_near, h_blend], [v_far, v_near, v_blend]] =
            smooth_tables(size, &SMOOTH_TABLES);
        let rows_per_group = (16 / width).max(1);
        let index = match width {
            4 => Some(u8x32::from_slice(simd, &ROW_INDEX_4)),
            8 => Some(u8x32::from_slice(simd, &ROW_INDEX_8)),
            _ => None,
        };
        let rows = {
            #[inline(always)]
            |row_terms: &[u16; LANE_LEN], row: usize| match index {
                Some(index) => {
                    u16x16::block_splat(u16x8::from_slice(simd, &row_terms[row..row + 8]))
                        .swizzle_dyn_within_blocks(index)
                }
                None => u16x16::splat(simd, row_terms[row]),
            }
        };
        let full = u16x16::splat(simd, 64);
        let blend = {
            #[inline(always)]
            |pred: u16x16<S>, edge: u16x16<S>, weight: u16x16<S>| {
                (pred * (full - weight) + edge * weight + 32) >> 6
            }
        };
        let (round_h, round_v) = (1u16 << (log2_width - 1), 1u16 << (log2_height - 1));
        for chunk in (0..width).step_by(16) {
            let columns = {
                #[inline(always)]
                |column_terms: &[u16; LANE_LEN]| {
                    u16x16::from_slice(simd, &column_terms[chunk..chunk + 16])
                }
            };
            let (top, far, s_left) = (columns(above), columns(h_far), columns(h_blend));
            let right_near = columns(h_near) * right + round_h;
            let mut rest = &mut *output;
            for row in (0..height).step_by(rows_per_group) {
                let vertical = {
                    #[inline(always)]
                    || {
                        let bottom_near = rows(v_near, row) * bottom + round_v;
                        let pred = (top * rows(v_far, row) + bottom_near) >> log2_height;
                        blend(pred, top, rows(v_blend, row))
                    }
                };
                let horizontal = {
                    #[inline(always)]
                    || {
                        let left = rows(left, row);
                        blend((left * far + right_near) >> log2_width, left, s_left)
                    }
                };
                let value = match mode {
                    IntraSmoothMode::SmoothVertical => vertical(),
                    IntraSmoothMode::SmoothHorizontal => horizontal(),
                    IntraSmoothMode::Smooth => (vertical() + horizontal() + 1) >> 1,
                };
                if width >= 16 {
                    if let Some(out) = rest.get_mut(chunk..).and_then(<[P]>::first_chunk_mut) {
                        P::store16(simd, value, out);
                    }
                    rest = core::mem::take(&mut rest)
                        .get_mut(stride..)
                        .unwrap_or_default();
                    continue;
                }
                let mut lanes = [P::default(); 16];
                P::store16(simd, value, &mut lanes);
                rest = if width == 4 {
                    publish_rows::<P, 4>(&lanes, rest, stride)
                } else {
                    publish_rows::<P, 8>(&lanes, rest, stride)
                };
            }
        }
    });
}

#[derive(Clone, Copy)]
struct SmoothBlockU8 {
    size: IntraRectBlockSize,
    mode: IntraSmoothMode,
    corners: [u8; 2],
}

#[cfg(target_arch = "x86_64")]
#[inline]
pub(crate) fn smooth_avx2_token<T: ReconSample>(
    backend: SimdBackend,
) -> Option<fearless_simd::Avx2> {
    if T::MAX_VALUE == u16::from(u8::MAX) {
        backend.avx2_token()
    } else {
        None
    }
}

#[inline]
fn predict_smooth_u8(
    backend: SimdBackend,
    block: SmoothBlockU8,
    left: &[u8; LANE_LEN],
    above: &[u8],
    output: &mut [u8],
    stride: usize,
) {
    let SmoothBlockU8 {
        size,
        mode,
        corners,
    } = block;
    let width = size.width();
    let Some(above) = above.get(..width) else {
        return;
    };
    #[cfg(target_arch = "x86_64")]
    if let Some(token) = smooth_avx2_token::<u8>(backend) {
        return smooth_u8_avx2(token, block, left, above, output, stride);
    }
    let corners = corners.map(u16::from);
    splot_core::with_simd!(backend, simd => {
        let widen = |src: &[u8], dst: &mut [u16]| {
            let (chunks, rest) = src.as_chunks::<16>();
            for (d, s) in dst.as_chunks_mut::<16>().0.iter_mut().zip(chunks) {
                let (lo, hi) = simd.widen_u8x16(u8x16::from_slice(simd, s));
                simd.combine_u16x8(lo, hi).store_array(d);
            }
            if !rest.is_empty() {
                let padded = crate::sample_range::zero_padded_group::<u8, 16>(rest);
                let (lo, hi) = simd.widen_u8x16(u8x16::from_slice(simd, &padded));
                let widened = simd.combine_u16x8(lo, hi).to_array();
                let offset = chunks.len() * 16;
                dst[offset..offset + rest.len()].copy_from_slice(&widened[..rest.len()]); // splot-copy-ok: widen short smooth above edge
            }
        };
        let (mut left_wide, mut row, mut top) = ([0u16; LANE_LEN], [0u16; MAX_SMOOTH_SIDE], [0; LANE_LEN]);
        widen(left, &mut left_wide);
        widen(above, &mut row);
        above_lanes(&row, width, &mut top);
        smooth_lanes(simd, size, mode, [&left_wide, &top], corners, output, stride);
    });
}

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    #[inline]
    fn smooth_u8_avx2(
        token: Avx2,
        block: SmoothBlockU8,
        left: &[u8; LANE_LEN],
        above: &[u8],
        output: &mut [u8],
        stride: usize,
    ) {
        use core::arch::x86_64::{
            __m256i, _mm_cvtepu8_epi16, _mm_packus_epi16, _mm_set1_epi32, _mm_set1_epi64x,
            _mm256_add_epi16, _mm256_avg_epu16, _mm256_broadcastsi128_si256,
            _mm256_castsi256_si128, _mm256_cvtepu8_epi16, _mm256_extracti128_si256,
            _mm256_mulhrs_epi16, _mm256_set1_epi16, _mm256_shuffle_epi8, _mm256_sub_epi16,
        };
        use fearless_simd::{SimdFrom, u16x8};
        let SmoothBlockU8 {
            size,
            mode,
            corners,
        } = block;
        let width = size.width();
        // At most 64 rows, so every row-term read below stays inside its table.
        let height = size.height().min(MAX_SMOOTH_SIDE);
        let [[h_far, _, h_blend], [v_far, _, v_blend]] = smooth_tables(size, &MULHRS_TABLES);
        let right = _mm256_set1_epi16(i16::from(corners[0]));
        let bottom = _mm256_set1_epi16(i16::from(corners[1]));
        macro_rules! columns {
            ($terms:expr, $chunk:expr) => {{
                let lanes: __m256i = u16x16::from_slice(token, &$terms[$chunk..$chunk + 16]).into();
                lanes
            }};
        }
        macro_rules! vertical {
            ($top:expr, $v_far:expr, $v_blend:expr) => {{
                let top = $top;
                let pred = _mm256_add_epi16(
                    bottom,
                    _mm256_mulhrs_epi16(_mm256_sub_epi16(top, bottom), $v_far),
                );
                _mm256_add_epi16(
                    pred,
                    _mm256_mulhrs_epi16(_mm256_sub_epi16(top, pred), $v_blend),
                )
            }};
        }
        macro_rules! horizontal {
            ($left:expr, $far:expr, $s_left:expr) => {{
                let left = $left;
                let pred = _mm256_add_epi16(
                    right,
                    _mm256_mulhrs_epi16(_mm256_sub_epi16(left, right), $far),
                );
                _mm256_add_epi16(
                    pred,
                    _mm256_mulhrs_epi16(_mm256_sub_epi16(left, pred), $s_left),
                )
            }};
        }
        macro_rules! pack {
            ($value:expr) => {{
                let value = $value;
                u8x16::simd_from(
                    token,
                    _mm_packus_epi16(
                        _mm256_castsi256_si128(value),
                        _mm256_extracti128_si256::<1>(value),
                    ),
                )
            }};
        }
        if width >= 16 {
            for chunk in (0..width.min(MAX_SMOOTH_SIDE)).step_by(16) {
                let top = _mm256_cvtepu8_epi16(
                    u8x16::from_slice(token, &above[chunk..chunk + 16]).into(),
                );
                let far = columns!(h_far, chunk);
                let s_left = columns!(h_blend, chunk);
                macro_rules! run {
                    ($value:expr) => {
                        for row in 0..height {
                            let packed = pack!($value(row));
                            if let Some(out) = output
                                .get_mut(row * stride + chunk..)
                                .and_then(<[u8]>::first_chunk_mut::<16>)
                            {
                                packed.store_slice(out);
                            }
                        }
                    };
                }
                let v = |row: usize| {
                    vertical!(
                        top,
                        _mm256_set1_epi16(v_far[row] as i16),
                        _mm256_set1_epi16(v_blend[row] as i16)
                    )
                };
                let h =
                    |row: usize| horizontal!(_mm256_set1_epi16(i16::from(left[row])), far, s_left);
                match mode {
                    IntraSmoothMode::SmoothVertical => run!(v),
                    IntraSmoothMode::SmoothHorizontal => run!(h),
                    IntraSmoothMode::Smooth => run!(|row| _mm256_avg_epu16(v(row), h(row))),
                }
            }
            return;
        }
        let (index, top) = match (above.first_chunk::<4>(), above.first_chunk::<8>()) {
            (_, Some(&row)) if width == 8 => {
                (&ROW_INDEX_8, _mm_set1_epi64x(i64::from_le_bytes(row)))
            }
            (Some(&row), _) => (&ROW_INDEX_4, _mm_set1_epi32(i32::from_le_bytes(row))),
            _ => return,
        };
        let index: __m256i = u8x32::from_slice(token, index).into();
        let top = _mm256_cvtepu8_epi16(top);
        let far = columns!(h_far, 0);
        let s_left = columns!(h_blend, 0);
        let rows_per_group = 16 >> size.log2_width();
        macro_rules! rows {
            ($terms:expr, $row:expr) => {
                _mm256_shuffle_epi8(
                    _mm256_broadcastsi128_si256(
                        u16x8::from_slice(token, &$terms[$row..$row + 8]).into(),
                    ),
                    index,
                )
            };
        }
        let v = |row: usize| vertical!(top, rows!(v_far, row), rows!(v_blend, row));
        let h = |row: usize| {
            let left = _mm256_shuffle_epi8(
                _mm256_broadcastsi128_si256(_mm_cvtepu8_epi16(
                    u8x16::from_slice(token, &left[row..row + 16]).into(),
                )),
                index,
            );
            horizontal!(left, far, s_left)
        };
        macro_rules! run {
            ($value:expr) => {{
                let mut rest = &mut *output;
                let mut row = 0;
                while row < height {
                    let lanes: [u8; 16] = pack!($value(row)).into();
                    rest = if width == 4 {
                        publish_rows::<u8, 4>(&lanes, rest, stride)
                    } else {
                        publish_rows::<u8, 8>(&lanes, rest, stride)
                    };
                    row += rows_per_group;
                }
            }};
        }
        match mode {
            IntraSmoothMode::SmoothVertical => run!(v),
            IntraSmoothMode::SmoothHorizontal => run!(h),
            IntraSmoothMode::Smooth => run!(|row| _mm256_avg_epu16(v(row), h(row))),
        }
    }
);

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    #[inline]
    fn smooth_u16_avx2(
        token: Avx2,
        size: IntraRectBlockSize,
        mode: IntraSmoothMode,
        corners: [u16; 2],
        left: &[u16; LANE_LEN],
        above: &[u16],
        out: (&mut [u16], usize),
    ) {
        let (output, stride) = out;
        use core::arch::x86_64::{
            __m256i, _mm_set1_epi64x, _mm256_add_epi16, _mm256_avg_epu16,
            _mm256_broadcastsi128_si256, _mm256_mulhrs_epi16, _mm256_set1_epi16,
            _mm256_shuffle_epi8, _mm256_sub_epi16,
        };
        use fearless_simd::{SimdFrom, u16x8};
        let width = size.width();
        let height = size.height().min(MAX_SMOOTH_SIDE);
        let [[h_far, _, h_blend], [v_far, _, v_blend]] = smooth_tables(size, &MULHRS_TABLES);
        let right = _mm256_set1_epi16(corners[0] as i16);
        let bottom = _mm256_set1_epi16(corners[1] as i16);
        macro_rules! columns {
            ($terms:expr, $chunk:expr) => {{
                let lanes: __m256i = u16x16::from_slice(token, &$terms[$chunk..$chunk + 16]).into();
                lanes
            }};
        }
        macro_rules! vertical {
            ($top:expr, $v_far:expr, $v_blend:expr) => {{
                let top = $top;
                let pred = _mm256_add_epi16(
                    bottom,
                    _mm256_mulhrs_epi16(_mm256_sub_epi16(top, bottom), $v_far),
                );
                _mm256_add_epi16(
                    pred,
                    _mm256_mulhrs_epi16(_mm256_sub_epi16(top, pred), $v_blend),
                )
            }};
        }
        macro_rules! horizontal {
            ($left:expr, $far:expr, $s_left:expr) => {{
                let left = $left;
                let pred = _mm256_add_epi16(
                    right,
                    _mm256_mulhrs_epi16(_mm256_sub_epi16(left, right), $far),
                );
                _mm256_add_epi16(
                    pred,
                    _mm256_mulhrs_epi16(_mm256_sub_epi16(left, pred), $s_left),
                )
            }};
        }
        if width >= 16 {
            for chunk in (0..width.min(MAX_SMOOTH_SIDE)).step_by(16) {
                let top: __m256i = u16x16::from_slice(token, &above[chunk..chunk + 16]).into();
                let far = columns!(h_far, chunk);
                let s_left = columns!(h_blend, chunk);
                macro_rules! run {
                    ($value:expr) => {
                        for row in 0..height {
                            let val = u16x16::simd_from(token, $value(row));
                            if let Some(out) = output
                                .get_mut(row * stride + chunk..)
                                .and_then(<[u16]>::first_chunk_mut::<16>)
                            {
                                val.store_slice(out);
                            }
                        }
                    };
                }
                let v = |row: usize| {
                    vertical!(
                        top,
                        _mm256_set1_epi16(v_far[row] as i16),
                        _mm256_set1_epi16(v_blend[row] as i16)
                    )
                };
                let h = |row: usize| horizontal!(_mm256_set1_epi16(left[row] as i16), far, s_left);
                match mode {
                    IntraSmoothMode::SmoothVertical => run!(v),
                    IntraSmoothMode::SmoothHorizontal => run!(h),
                    IntraSmoothMode::Smooth => run!(|row| _mm256_avg_epu16(v(row), h(row))),
                }
            }
            return;
        }
        let (index, top) = match (above.first_chunk::<4>(), above.first_chunk::<8>()) {
            (_, Some(row)) if width == 8 => (
                &ROW_INDEX_8,
                _mm256_broadcastsi128_si256(u16x8::from_slice(token, row).into()),
            ),
            (Some(row), _) => {
                let mut bytes = [0u8; 8];
                for i in 0..4 {
                    let le = row[i].to_le_bytes();
                    bytes[2 * i] = le[0];
                    bytes[2 * i + 1] = le[1];
                }
                (
                    &ROW_INDEX_4,
                    _mm256_broadcastsi128_si256(_mm_set1_epi64x(i64::from_le_bytes(bytes))),
                )
            }
            _ => return,
        };
        let index: __m256i = u8x32::from_slice(token, index).into();
        let far = columns!(h_far, 0);
        let s_left = columns!(h_blend, 0);
        let rows_per_group = 16 >> size.log2_width();
        macro_rules! rows {
            ($terms:expr, $row:expr) => {
                _mm256_shuffle_epi8(
                    _mm256_broadcastsi128_si256(
                        u16x8::from_slice(token, &$terms[$row..$row + 8]).into(),
                    ),
                    index,
                )
            };
        }
        let v = |row: usize| vertical!(top, rows!(v_far, row), rows!(v_blend, row));
        let h = |row: usize| horizontal!(rows!(left, row), far, s_left);
        macro_rules! run {
            ($value:expr) => {{
                let mut rest = &mut *output;
                let mut row = 0;
                while row < height {
                    let lanes: [u16; 16] = u16x16::simd_from(token, $value(row)).into();
                    rest = if width == 4 {
                        publish_rows::<u16, 4>(&lanes, rest, stride)
                    } else {
                        publish_rows::<u16, 8>(&lanes, rest, stride)
                    };
                    row += rows_per_group;
                }
            }};
        }
        match mode {
            IntraSmoothMode::SmoothVertical => run!(v),
            IntraSmoothMode::SmoothHorizontal => run!(h),
            IntraSmoothMode::Smooth => run!(|row| _mm256_avg_epu16(v(row), h(row))),
        }
    }
);

#[inline]
pub(crate) fn publish_rows<'a, T: Copy, const N: usize>(
    lanes: &[T; 16],
    mut rows: &'a mut [T],
    stride: usize,
) -> &'a mut [T] {
    for samples in lanes.as_chunks::<N>().0 {
        if let Some(out) = rows.first_chunk_mut::<N>() {
            *out = *samples;
        }
        rows = core::mem::take(&mut rows)
            .get_mut(stride..)
            .unwrap_or_default();
    }
    rows
}

#[cfg(test)]
pub(crate) fn predict_smooth_sample<T: ReconSample>(
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    mode: IntraSmoothMode,
    edges: IntraSmoothEdges<'_, T>,
    row: usize,
    col: usize,
) -> Result<T> {
    let (top, left, bl, tr) = (
        i32::from(edges.above[col].to_u16()),
        i32::from(edges.left[row].to_u16()),
        i32::from(edges.left[size.height()].to_u16()),
        i32::from(edges.above[size.width()].to_u16()),
    );
    let scale = round2_i32(
        i32::from(size.log2_width()) + i32::from(size.log2_height()) - 4,
        2,
    ) as u8;
    let s_top = BLEND_WEIGHT_MAX >> ((row << 1) >> scale).min(6);
    let s_left = BLEND_WEIGHT_MAX >> ((col << 1) >> scale).min(6);
    let pred_h = tr
        + round2_i32(
            (left - tr) * (size.width() - 1 - col) as i32,
            u32::from(size.log2_width()),
        );
    let pred_v = bl
        + round2_i32(
            (top - bl) * (size.height() - 1 - row) as i32,
            u32::from(size.log2_height()),
        );
    let pred_h2 = pred_h + round2_i32((left - pred_h) * s_left, 6);
    let pred_v2 = pred_v + round2_i32((top - pred_v) * s_top, 6);
    let pred = match mode {
        IntraSmoothMode::SmoothHorizontal => pred_h2,
        IntraSmoothMode::SmoothVertical => pred_v2,
        IntraSmoothMode::Smooth => round2_i32(pred_v2 + pred_h2, 1),
    };
    if pred < 0 || pred > i32::from(bit_depth.max_sample()) {
        return Err(ReconError::InvalidBounds {
            context: "IntraSmoothPredictionOutOfRange",
        });
    }
    T::try_from_u16(pred as u16)
}

#[cfg(test)]
mod tests {
    use super::*;
    use BitDepth::{Eight as B8, Ten as B10};
    use IntraSmoothEdges as SmE;
    use IntraSmoothMode as SmM;
    use predict_intra_smooth_rect_into_with as smooth;

    fn rs(lw: u8, lh: u8) -> IntraRectBlockSize {
        IntraRectBlockSize::new(lw, lh).unwrap()
    }

    #[test]
    fn smooth_golden_vectors_stride_validation_and_lane_oracle() {
        let be = crate::test_backend();
        let (left, above) = ([20u8, 40, 60, 80, 100], [10u8, 30, 50, 70, 90]);
        for (mode, want) in [
            (
                SmM::SmoothHorizontal,
                [
                    29u8, 51, 71, 90, 47, 62, 77, 90, 64, 73, 82, 90, 82, 84, 88, 90,
                ],
            ),
            (
                SmM::SmoothVertical,
                [
                    22, 39, 57, 74, 49, 61, 72, 83, 76, 81, 87, 92, 100, 100, 100, 100,
                ],
            ),
            (
                SmM::Smooth,
                [
                    26, 45, 64, 82, 48, 62, 75, 87, 70, 77, 85, 91, 91, 92, 94, 95,
                ],
            ),
        ] {
            let mut out = [99u8; 24];
            smooth(be, B8, rs(2, 2), mode, SmE::new(&left, &above), &mut out, 6).unwrap();
            for row in 0..4 {
                assert_eq!(
                    (&out[row * 6..row * 6 + 4], &out[row * 6 + 4..row * 6 + 6]),
                    (&want[row * 4..row * 4 + 4], &[99, 99][..])
                );
            }
        }
        let (mut o8, mut o16) = ([9u8; 16], [0u16; 16]);
        for (lt, ab) in [(&[1u8; 4][..], &[1u8; 5][..]), (&[1; 5], &[1; 4])] {
            assert!(matches!(
                smooth(be, B8, rs(2, 2), SmM::Smooth, SmE::new(lt, ab), &mut o8, 4),
                Err(ReconError::BufferLengthMismatch { .. })
            ));
        }
        assert_eq!(o8, [9u8; 16]);
        for (lt, ab) in [([1, 300, 1, 1, 1], [1; 5]), ([1; 5], [1, 1, 1, 1, 300])] {
            assert!(matches!(
                smooth(
                    be,
                    B8,
                    rs(2, 2),
                    SmM::Smooth,
                    SmE::new(&lt, &ab),
                    &mut o16,
                    4
                ),
                Err(ReconError::SampleOutOfRange { .. })
            ));
        }
        assert!(matches!(
            predict_smooth_sample(
                B8,
                rs(2, 2),
                SmM::SmoothHorizontal,
                SmE::new(&[65535u16, 0, 0, 0, 0], &[0, 0, 0, 0, 65535]),
                0,
                0
            ),
            Err(ReconError::InvalidBounds { .. })
        ));
        assert!(matches!(
            smooth(
                be,
                B10,
                rs(2, 2),
                SmM::Smooth,
                SmE::new(&[1u8; 5], &[1; 5]),
                &mut o8,
                4
            ),
            Err(ReconError::SampleTypeUnsupportedBitDepth {
                sample_type: "u8",
                bit_depth: B10
            })
        ));
        assert!(matches!(
            smooth(
                be,
                B8,
                rs(2, 2),
                SmM::Smooth,
                SmE::new(&left, &above),
                &mut o8[..15],
                3
            ),
            Err(ReconError::StrideTooSmall { .. })
        ));
        assert!(matches!(
            smooth(
                be,
                B8,
                rs(2, 2),
                SmM::Smooth,
                SmE::new(&left, &above),
                &mut o8[..15],
                4
            ),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
        assert!(matches!(
            smooth(
                be,
                B8,
                rs(6, 6),
                SmM::Smooth,
                SmE::new(&[1u8; 65], &[1; 65]),
                &mut [],
                usize::MAX
            ),
            Err(ReconError::ArithmeticOverflow { .. })
        ));
        #[cfg_attr(not(target_arch = "x86_64"), allow(unused_mut))]
        let mut selections = vec![KernelSelection::default()];
        #[cfg(target_arch = "x86_64")]
        if let Some(_v4) = crate::wide_kernels::test_support::native_avx512() {
            let resolved = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Avx512)
                .expect("avx512 host");
            selections.push(KernelSelection::of(resolved));
        }
        let mut st = 0x9e37_79b9_7f4a_7c15u64;
        for bd in [B8, B10] {
            let (max, span) = (bd.max_sample(), u64::from(bd.max_sample()) + 1);
            for lw in 2..=6u8 {
                for lh in 2..=6u8 {
                    let sz = rs(lw, lh);
                    let mut mk = |len: usize, pat: u8| -> Vec<u16> {
                        (0..=len)
                            .map(|idx| match pat {
                                0 => 0,
                                1 => max,
                                2 => max * u16::from(idx & 1 != 0),
                                _ => (crate::lcg_next(&mut st) % span) as u16,
                            })
                            .collect()
                    };
                    let pat = (lw + lh) % 4;
                    let (lt, ab) = (mk(sz.height(), pat), mk(sz.width(), (pat + 1) % 4));
                    for mode in [SmM::Smooth, SmM::SmoothVertical, SmM::SmoothHorizontal] {
                        let stride = sz.width() + 3;
                        for &kernels in &selections {
                            let mut act = vec![0u16; stride * sz.height()];
                            predict_intra_smooth_rect_into_with_kernels(
                                be,
                                kernels,
                                bd,
                                sz,
                                mode,
                                SmE::new(&lt, &ab),
                                &mut act,
                                stride,
                            )
                            .unwrap();
                            for row in 0..sz.height() {
                                for col in 0..sz.width() {
                                    assert_eq!(
                                        act[row * stride + col],
                                        predict_smooth_sample(
                                            bd,
                                            sz,
                                            mode,
                                            SmE::new(&lt, &ab),
                                            row,
                                            col
                                        )
                                        .unwrap()
                                    );
                                }
                            }
                            if bd == B8 {
                                let (l8, a8): (Vec<u8>, Vec<u8>) = (
                                    lt.iter().map(|&v| v as u8).collect(),
                                    ab.iter().map(|&v| v as u8).collect(),
                                );
                                let mut nar = vec![0u8; act.len()];
                                predict_intra_smooth_rect_into_with_kernels(
                                    be,
                                    kernels,
                                    bd,
                                    sz,
                                    mode,
                                    SmE::new(&l8, &a8),
                                    &mut nar,
                                    stride,
                                )
                                .unwrap();
                                assert!(nar.iter().map(|&v| u16::from(v)).eq(act.iter().copied()));
                            }
                        }
                    }
                }
            }
        }
    }
}
