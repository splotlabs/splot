// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The § 7.13.3.6 refine-MV search: the eight-bit bilinear window of each unclamped reference as bytes, and the SADs between two byte or `u16` windows.

use super::*;

const fn window_reach(width: usize) -> usize {
    if width == 24 { 31 } else { 16 }
}

/// Predicts the bilinear window of a `w x h` unit from its 1/16-sample `start`, or returns `None` when the plane lacks its samples.
#[inline]
pub(super) fn bilinear_window_u8<T: ReconSample>(
    backend: SimdBackend,
    plane: &super::SearchPlane<'_, T>,
    start: [i32; 2],
    [w, h]: [usize; 2],
    output: &mut [u8],
) -> Option<()> {
    let [x, y] = start.map(|start| (start >> 4) + 1);
    if x >= 0 && y >= 0 && x + w as i32 - 1 <= plane.end[0] && y + h as i32 - 1 <= plane.end[1] {
        let stride = plane.view.stride_samples();
        let source = T::u8_slice(plane.view.samples())?.get(y as usize * stride + x as usize..)?;
        if (h - 2) * stride + window_reach(w) <= source.len() {
            filter_window(backend, source, stride, start, [w, h], output);
            return Some(());
        }
    }
    border_window(backend, plane, start, [w, h], output)
}

#[cfg(target_arch = "x86_64")]
#[inline]
pub(super) fn bilinear_window_u8_v4<T: ReconSample>(
    backend: SimdBackend,
    v4: splot_core::simd::Avx512V4,
    plane: &super::SearchPlane<'_, T>,
    start: [i32; 2],
    size @ [w, h]: [usize; 2],
    output: &mut [u8],
) -> Option<()> {
    let [x, y] = start.map(|s| (s >> 4) + 1);
    if x >= 0 && y >= 0 && x + w as i32 - 1 <= plane.end[0] && y + h as i32 - 1 <= plane.end[1] {
        let stride = plane.view.stride_samples();
        let src = T::u8_slice(plane.view.samples())?.get(y as usize * stride + x as usize..)?;
        if (h - 2) * stride + window_reach(w) <= src.len() {
            let phases = start.map(|s| (s & SUBPEL_MASK) as u8);
            if w == 16
                && phases != [0, 0]
                && crate::avx512_v4::refinemv_window_u8(v4, src, [0, stride], size, phases, output)
            {
                return Some(());
            }
            filter_window(backend, src, stride, start, size, output);
            return Some(());
        }
    }
    border_window(backend, plane, start, size, output)
}

#[inline(never)]
fn border_window<T: ReconSample>(
    backend: SimdBackend,
    plane: &super::SearchPlane<'_, T>,
    start: [i32; 2],
    size @ [w, h]: [usize; 2],
    output: &mut [u8],
) -> Option<()> {
    let view = plane.view.as_u8()?;
    let params = plane.params(start, size, BitDepth::Eight)?;
    let whole = [view.width() as i32 - 1, view.height() as i32 - 1];
    let unclipped = super::SearchPlane::new(view, whole).params(start, size, BitDepth::Eight);
    let [x, y] = start.map(|start| (start >> 4) + 1);
    let reach = window_reach(w);
    if unclipped.is_some_and(|unclipped| unclipped.bounds() == params.bounds())
        && let Some((source, stride, origin)) =
            view.direct_padded_border_window(x, y, w - 1, h - 1, reach, params.bounds())
    {
        filter_window(backend, &source[origin..], stride, start, size, output);
        return Some(());
    }
    super::refinemv_window::predict_window(backend, view, &params, output)
}

#[inline]
fn filter_window(
    backend: SimdBackend,
    source: &[u8],
    stride: usize,
    start: [i32; 2],
    [w, h]: [usize; 2],
    output: &mut [u8],
) {
    let phases = start.map(|start| (start & SUBPEL_MASK) as u8);
    if phases == [0, 0] {
        if w == 16 {
            copy_fullpel_rows::<16>(source, stride, h, output);
        } else {
            copy_fullpel_rows::<24>(source, stride, h, output);
        }
        return;
    }
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = backend.avx2_token() {
        return avx2::window(t, source, [0, stride], [w, h], phases, output);
    }
    #[cfg(target_arch = "aarch64")]
    if let Some(t) = backend.neon_token() {
        return neon::window(t, source, [0, stride], [w, h], phases, output);
    }
    splot_core::with_simd!(backend, simd => {
        generic::window(simd, source, [0, stride], [w, h], phases, output);
    });
}

#[inline(never)]
fn copy_fullpel_rows<const W: usize>(source: &[u8], stride: usize, h: usize, output: &mut [u8]) {
    let rows = &mut output[..(h - 1) * W];
    for (row, samples) in rows.as_chunks_mut::<W>().0[1..]
        .iter_mut()
        .zip(source.chunks(stride))
    {
        row[0] = samples[0];
        row[1..].copy_from_slice(&samples[..W - 1]); // splot-copy-ok: full-pel prediction
    }
    rows.copy_within(W..2 * W, 0); // splot-copy-ok: replicate the first clipped prediction row
}

pub(super) fn phases(params: &SubpelPredictParams) -> [u8; 2] {
    [params.start_x, params.start_y].map(|start| ((start >> 6) & SUBPEL_MASK) as u8)
}

/// Predicts a bilinear block of eight-bit storage, `w` a multiple of 8 and `h` even, whose taps all lie inside its clip bounds and the plane into `output` at `stride` using caller-selected `backend`, or returns `false` without writing for any other block.
#[must_use]
pub fn subpel_predict_bilinear_u8_with<T: ReconSample>(
    backend: SimdBackend,
    view: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
    output: &mut [u16],
    stride: usize,
) -> bool {
    let Some((samples, geometry, phases)) = prepare_bilinear_u8(view, params, output, stride)
    else {
        return false;
    };
    block(backend, samples, geometry, phases, output, stride);
    true
}

/// Predicts a bilinear block of `size`, `w` a multiple of 8 and `h` even, at `phases` in 1/16 samples from the first sample and stride of its area, which is a column and a row larger, into `output` at `stride` using caller-selected `backend`. Returns `false` without writing for another size or if a sample is missing.
#[must_use]
#[inline]
pub fn bilinear_area_with<T: ReconSample>(
    backend: SimdBackend,
    (samples, samples_stride): (&[T], usize),
    size @ [w, h]: [usize; 2],
    phases: [u8; 2],
    output: &mut [u16],
    stride: usize,
) -> bool {
    let last_load = if T::u8_slice(&[]).is_some() { 8 } else { 1 };
    let end = h * samples_stride + w + last_load;
    if w == 0
        || !w.is_multiple_of(8)
        || h == 0
        || !h.is_multiple_of(2)
        || stride < w
        || output.len() < (h - 1) * stride + w
        || samples.len() < end
        || u32::try_from(end).is_err()
    {
        return false;
    }
    block(
        backend,
        samples,
        ([0, samples_stride], size),
        phases,
        output,
        stride,
    );
    true
}

#[inline]
fn block<T: ReconSample>(
    backend: SimdBackend,
    samples: &[T],
    geometry: ([usize; 2], [usize; 2]),
    phases: [u8; 2],
    output: &mut [u16],
    stride: usize,
) {
    #[cfg(target_arch = "x86_64")]
    if let (Some(t), Some(samples)) = (backend.avx2_token(), T::u8_slice(samples)) {
        return avx2::block(t, samples, geometry, phases, output, stride);
    }
    splot_core::with_simd!(backend, simd => {
        generic::block(simd, samples, geometry, phases, output, stride);
    });
}

type PreparedBilinearU8<'a> = (&'a [u8], ([usize; 2], [usize; 2]), [u8; 2]);

#[inline]
pub(super) fn prepare_bilinear_u8<'a, T: ReconSample>(
    view: &PlaneSlice<'a, T>,
    params: &SubpelPredictParams,
    output: &[u16],
    stride: usize,
) -> Option<PreparedBilinearU8<'a>> {
    let (w, h) = (params.w, params.h);
    let (x0, y0) = (
        params.start_x >> SCALE_SUBPEL_BITS,
        params.start_y >> SCALE_SUBPEL_BITS,
    );
    let view = view.as_u8()?;
    if params.interp != InterpolationFilter::Bilinear
        || (params.step_x, params.step_y) != (1 << SCALE_SUBPEL_BITS, 1 << SCALE_SUBPEL_BITS)
        || w == 0
        || !w.is_multiple_of(8)
        || h == 0
        || !h.is_multiple_of(2)
        || stride < w
        || output.len() < (h - 1) * stride + w
    {
        return None;
    }
    if x0 >= params.first_x.max(0)
        && y0 >= params.first_y.max(0)
        && x0 + w as i32 <= params.last_x.min(view.width() as i32 - 1)
        && y0 + h as i32 <= params.last_y.min(view.readable_rows() as i32 - 1)
    {
        let origin = y0 as usize * view.stride_samples() + x0 as usize;
        let last_load = origin + h * view.stride_samples() + w + 8;
        if last_load <= view.samples().len() && u32::try_from(last_load).is_ok() {
            return Some((
                view.samples(),
                ([origin, view.stride_samples()], [w, h]),
                phases(params),
            ));
        }
    }
    let (backing, stride_samples, origin) =
        view.direct_padded_border_window(x0, y0, w + 1, h + 1, w + 8, params.bounds())?;
    u32::try_from(origin + h * stride_samples + w + 8).ok()?;
    Some((backing, ([origin, stride_samples], [w, h]), phases(params)))
}

/// The § 7.13.3.6 search positions `(dy, dx)` in `Refinemv_Neighbors` order.
pub const REFINEMV_NEIGHBORS: [(i32, i32); 24] = {
    let mut out = [(0, 0); 24];
    let mut index = 0;
    let mut position = 0;
    while position < 25 {
        if position != 12 {
            out[index] = (position / 5 - 2, position % 5 - 2);
            index += 1;
        }
        position += 1;
    }
    out
};

const MASK_12_16: [u8; 16] = [
    255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0, 0,
];
const MASK_HIGH4_16: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 255, 255];

/// The § 7.13.3.6 SAD of a 12 or 20 samples wide and high area over every other row, given by its first sample and stride in both references, using caller-selected `backend`. Returns `None` for another size or if a sample is missing.
#[must_use]
pub fn refinemv_area_sad_with<T: ReconSample>(
    backend: SimdBackend,
    areas: [(&[T], usize); 2],
    size: [usize; 2],
) -> Option<u32> {
    refinemv_area_sad_with_kernels(backend, crate::KernelSelection::default(), areas, size)
}

/// [`refinemv_area_sad_with`] using caller-selected `kernels`.
#[doc(hidden)]
#[must_use]
pub fn refinemv_area_sad_with_kernels<T: ReconSample>(
    backend: SimdBackend,
    kernels: crate::KernelSelection,
    areas: [(&[T], usize); 2],
    size @ [w, h]: [usize; 2],
) -> Option<u32> {
    let _ = kernels;
    if !matches!([w, h], [12 | 20, 12 | 20]) {
        return None;
    }
    let strides = areas.map(|(_, stride)| stride);
    let [first, second] =
        areas.map(|(samples, stride)| samples.get(..(h - 2) * stride + w.max(16)));
    let (first, second) = (first?, second?);
    let (Some(first), Some(second)) = (T::u8_slice(first), T::u8_slice(second)) else {
        let planes = [T::u16_slice(first)?, T::u16_slice(second)?];
        #[cfg(target_arch = "x86_64")]
        if let Some(avx2) = backend.avx2_token() {
            return Some(avx2::area_sad_u16(avx2, planes, strides, size));
        }
        return Some(splot_core::with_simd!(backend, simd => {
            generic::area_sad_u16(simd, planes, strides, size)
        }));
    };
    let planes = [first, second];
    #[cfg(target_arch = "x86_64")]
    if let Some(avx2) = backend.avx2_token() {
        return Some(avx2::area_sad(avx2, planes, strides, size));
    }
    #[cfg(target_arch = "aarch64")]
    if let Some(neon) = backend.neon_token() {
        return Some(neon::area_sad(neon, planes, strides, size));
    }
    Some(
        splot_core::with_simd!(backend, simd => generic::area_sad(simd, planes, [0; 2], strides, size)),
    )
}

#[expect(clippy::inline_always, reason = "per refine-MV unit search")]
#[inline(always)]
fn best_offset(
    center: impl FnOnce() -> u32,
    neighbours: impl FnOnce() -> [u32; 24],
    threshold: u32,
    allow_center: bool,
) -> (i32, i32) {
    let mut best = (0, 0);
    let mut best_sad = u32::MAX;
    if allow_center {
        let center = center();
        best_sad = center - (center >> 3);
        if best_sad < threshold {
            return best;
        }
    }
    for ((dy, dx), sad) in REFINEMV_NEIGHBORS.into_iter().zip(neighbours()) {
        if sad < best_sad {
            best_sad = sad;
            best = (dx, dy);
        }
    }
    best
}

#[cfg(target_arch = "x86_64")]
pub(super) mod avx2 {
    use core::arch::x86_64::*;
    use fearless_simd::{Avx2, SimdBase, SimdFrom, u8x16, u8x32, u16x16};

    use crate::subpel_mc::refinemv_window::lanes_at;

    pub(in crate::subpel_mc) const fn pairs(first: usize, base: usize, m: usize) -> [u8; 32] {
        let mut out = [0u8; 32];
        let mut lane = 0;
        while lane < 16 {
            let column = first + lane;
            let left = if column == 0 { 0 } else { column - 1 };
            let left = if left > m - 1 { m - 1 } else { left };
            let right = if column > m - 1 { m - 1 } else { column };
            out[2 * lane] = (left - base) as u8;
            out[2 * lane + 1] = (right - base) as u8;
            lane += 1;
        }
        out
    }

    const PAIRS_16: [u8; 32] = pairs(0, 0, 15);
    const PAIRS_24_LOW: [u8; 32] = pairs(0, 0, 23);
    const PAIRS_24_HIGH: [u8; 32] = pairs(16, 15, 23);

    const fn row_mask(n: usize) -> [u8; 32] {
        let mut out = [0u8; 32];
        let mut lane = 0;
        while lane < n {
            out[lane] = u8::MAX;
            lane += 1;
        }
        out
    }

    const MASK_20: [u8; 32] = row_mask(20);

    const SHIFTS: [[u8; 32]; 5] = {
        let mut out = [[0x80; 32]; 5];
        let mut s = 0;
        while s < 5 {
            let mut lane = 0;
            while lane < 32 {
                if lane % 16 < 12 {
                    out[s][lane] = (s + lane % 16) as u8;
                }
                lane += 1;
            }
            s += 1;
        }
        out
    };

    #[inline]
    fn chunk_or_zero<const N: usize>(bytes: &[u8], at: usize) -> [u8; N] {
        bytes
            .get(at..)
            .and_then(<[u8]>::first_chunk::<N>)
            .copied()
            .unwrap_or([0; N])
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn load16(t: Avx2, bytes: &[u8], at: usize) -> __m128i {
        u8x16::load_array(t, chunk_or_zero::<16>(bytes, at)).into()
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn load32(t: Avx2, bytes: &[u8], at: usize) -> __m256i {
        u8x32::load_array(t, chunk_or_zero::<32>(bytes, at)).into()
    }

    fearless_simd::kernel! {
        #[inline]
        pub(in crate::subpel_mc) fn window(t: Avx2, source: &[u8], at: [usize; 2], size: [usize; 2], phases: [u8; 2], output: &mut [u8]) {
            let (at, phases) = (at.map(|at| at as u32), phases.map(i16::from));
            match size {
                [16, 16] => window_for::<16, 16, 256>(t, source, at, phases, output),
                [16, _] => window_for::<16, 24, 384>(t, source, at, phases, output),
                [_, 16] => window_for::<24, 16, 384>(t, source, at, phases, output),
                _ => window_for::<24, 24, 576>(t, source, at, phases, output),
            };
        }
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn window_for<const W: usize, const H: usize, const N: usize>(
        t: Avx2,
        source: &[u8],
        [origin, stride]: [u32; 2],
        [h_phase, v_phase]: [i16; 2],
        output: &mut [u8],
    ) -> Option<()> {
        let output = output.first_chunk_mut::<N>()?;
        let weights = _mm256_set1_epi16((h_phase << 8) | (16 - h_phase));
        let (low_pairs, high_pairs): (__m256i, __m256i) = if W == 24 {
            (
                u8x32::load_array(t, PAIRS_24_LOW).into(),
                u8x32::load_array(t, PAIRS_24_HIGH).into(),
            )
        } else {
            (
                u8x32::load_array(t, PAIRS_16).into(),
                _mm256_setzero_si256(),
            )
        };
        let (origin, stride) = (origin as usize, stride as usize);
        let reach = super::window_reach(W);
        let source = source.get(origin..origin + (H - 2) * stride + reach)?;
        let horizontal = |row: usize| -> Option<[__m256i; 2]> {
            let at = row * stride;
            let half = |bytes: &[u8; 16]| -> __m256i {
                _mm256_broadcastsi128_si256(u8x16::load_array_ref(t, bytes).into())
            };
            if W != 24 {
                let low = half(source.get(at..at + 16)?.first_chunk::<16>()?);
                let low = _mm256_maddubs_epi16(_mm256_shuffle_epi8(low, low_pairs), weights);
                return Some([low, low]);
            }
            let bytes = source.get(at..at + 31)?.first_chunk::<31>()?;
            let (low, high) = (half(bytes.first_chunk()?), half(bytes.last_chunk()?));
            Some([
                _mm256_maddubs_epi16(_mm256_shuffle_epi8(low, low_pairs), weights),
                _mm256_maddubs_epi16(_mm256_shuffle_epi8(high, high_pairs), weights),
            ])
        };
        let (top_weight, bottom_weight) =
            (_mm256_set1_epi16(16 - v_phase), _mm256_set1_epi16(v_phase));
        let bias = _mm256_set1_epi16(128);
        let blend = |top: __m256i, bottom: __m256i| {
            let sum = _mm256_add_epi16(
                _mm256_mullo_epi16(top, top_weight),
                _mm256_mullo_epi16(bottom, bottom_weight),
            );
            _mm256_srli_epi16::<8>(_mm256_add_epi16(sum, bias))
        };
        let mut top = horizontal(0)?;
        let mut blended = |row: usize| -> Option<[__m256i; 2]> {
            let bottom = if row == 0 { top } else { horizontal(row)? };
            let low = blend(top[0], bottom[0]);
            let high = if W == 24 {
                blend(top[1], bottom[1])
            } else {
                low
            };
            top = bottom;
            Some([low, high])
        };
        let pairs = W == 16;
        let slots = output.get_mut(..(H - 1) * W)?;
        for (index, slot) in slots.chunks_mut(if pairs { 32 } else { W }).enumerate() {
            let [low, high] = if pairs {
                let first = blended(2 * index)?[0];
                [
                    first,
                    if slot.len() == 32 {
                        blended(2 * index + 1)?[0]
                    } else {
                        first
                    },
                ]
            } else {
                blended(index)?
            };
            let packed = _mm256_permute4x64_epi64::<0b1101_1000>(_mm256_packus_epi16(low, high));
            if let Some(bytes) = slot.first_chunk_mut::<32>() {
                u8x32::<Avx2>::simd_from(t, packed).store_array(bytes);
            } else if let Some(bytes) = slot.first_chunk_mut::<16>() {
                u8x16::<Avx2>::simd_from(t, _mm256_castsi256_si128(packed)).store_array(bytes);
            }
            if W == 24
                && let Some(bytes) = slot.last_chunk_mut::<8>()
            {
                *bytes = _mm_cvtsi128_si64(_mm256_extracti128_si256::<1>(packed)).to_le_bytes();
            }
        }
        Some(())
    }

    const PAIRS_8: [u8; 32] = {
        let mut out = [0u8; 32];
        let mut lane = 0;
        while lane < 32 {
            let column = (lane % 16) / 2;
            out[lane] = (column + lane % 2) as u8;
            lane += 1;
        }
        out
    };

    fearless_simd::kernel! {
        #[inline]
        pub(in crate::subpel_mc) fn block(t: Avx2, source: &[u8], geometry: ([usize; 2], [usize; 2]), phases: [u8; 2], output: &mut [u16], stride: usize) {
            let (geometry, phases) = ((geometry.0.map(|at| at as u32), geometry.1), phases.map(i16::from));
            if geometry.1 == [8; 2] && stride == 8 { block_rows::<8>(t, source, geometry, phases, output, 8); }
            else { block_rows::<0>(t, source, geometry, phases, output, stride); }
        }
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn block_rows<const N: usize>(
        t: Avx2,
        source: &[u8],
        ([origin, source_stride], [w, h]): ([u32; 2], [usize; 2]),
        [h_phase, v_phase]: [i16; 2],
        output: &mut [u16],
        stride: usize,
    ) {
        let (w, h, stride) = if N > 0 { (N, N, N) } else { (w, h, stride) };
        let weights = _mm256_set1_epi16((h_phase << 8) | (16 - h_phase));
        let pairs: __m256i = u8x32::load_array(t, PAIRS_8).into();
        let (top_weight, bottom_weight) =
            (_mm256_set1_epi16(16 - v_phase), _mm256_set1_epi16(v_phase));
        let bias = _mm256_set1_epi16(128);
        for column in (0..w).step_by(8) {
            let rows = |first: usize| {
                let load = |row: usize| -> __m128i {
                    let at = origin + column as u32 + row.min(h) as u32 * source_stride;
                    lanes_at::<_, 16>(source, at).map_or(_mm_setzero_si128(), |bytes| {
                        u8x16::load_array_ref(t, bytes).into()
                    })
                };
                let bytes = _mm256_set_m128i(load(first + 1), load(first));
                _mm256_maddubs_epi16(_mm256_shuffle_epi8(bytes, pairs), weights)
            };
            let mut top = rows(0);
            for pair in 0..h / 2 {
                let next = rows(2 * pair + 2);
                let bottom = _mm256_permute2x128_si256::<0x21>(top, next);
                let sum = _mm256_add_epi16(
                    _mm256_mullo_epi16(top, top_weight),
                    _mm256_mullo_epi16(bottom, bottom_weight),
                );
                let values: [u16; 16] = *u16x16::<Avx2>::simd_from(
                    t,
                    _mm256_srli_epi16::<8>(_mm256_add_epi16(sum, bias)),
                );
                for (half, values) in values.as_chunks::<8>().0.iter().enumerate() {
                    let at = (2 * pair + half) * stride + column;
                    if let Some(slot) = output.get_mut(at..).and_then(<[u16]>::first_chunk_mut::<8>)
                    {
                        *slot = *values;
                    }
                }
                top = next;
            }
        }
    }

    fearless_simd::kernel! {
        #[inline]
        pub(in crate::subpel_mc) fn area_sad(t: Avx2, planes: [&[u8]; 2], strides: [usize; 2], size: [usize; 2]) -> u32 {
            let mut sum = _mm256_setzero_si256();
            if size[0] == 12 {
                let mask: __m128i = u8x16::load_array(t, super::MASK_12_16).into();
                let both = _mm256_set_m128i(mask, mask);
                let mut row = 0;
                while row < size[1] {
                    let x = _mm256_set_m128i(load16(t, planes[0], (row + 2) * strides[0]), load16(t, planes[0], row * strides[0]));
                    let y = _mm256_set_m128i(load16(t, planes[1], (row + 2) * strides[1]), load16(t, planes[1], row * strides[1]));
                    sum = _mm256_add_epi64(sum, _mm256_sad_epu8(_mm256_and_si256(x, both), _mm256_and_si256(y, both)));
                    row += 4;
                }
            } else {
                let mask: __m128i = u8x16::load_array(t, super::MASK_HIGH4_16).into();
                for (a, b) in planes[0].chunks(2 * strides[0]).zip(planes[1].chunks(2 * strides[1])) {
                    let x = _mm256_set_m128i(_mm_and_si128(load16(t, a, 4), mask), load16(t, a, 0));
                    let y = _mm256_set_m128i(_mm_and_si128(load16(t, b, 4), mask), load16(t, b, 0));
                    sum = _mm256_add_epi64(sum, _mm256_sad_epu8(x, y));
                }
            }
            _mm_cvtsi128_si64(fold(sum)) as u32
        }
    }

    fearless_simd::kernel! {
        #[inline]
        pub(in crate::subpel_mc) fn area_sad_u16(
            t: Avx2,
            planes: [&[u16]; 2],
            strides: [usize; 2],
            size: [usize; 2],
        ) -> u32 {
            use fearless_simd::{u16x8, u16x16, u32x8};
            let [w, h] = size;
            let mask12: __m256i = u16x16::load_array(
                t,
                [
                    u16::MAX,
                    u16::MAX,
                    u16::MAX,
                    u16::MAX,
                    u16::MAX,
                    u16::MAX,
                    u16::MAX,
                    u16::MAX,
                    u16::MAX,
                    u16::MAX,
                    u16::MAX,
                    u16::MAX,
                    0,
                    0,
                    0,
                    0,
                ],
            )
            .into();
            let high4: __m128i =
                u16x8::load_array(t, [0, 0, 0, 0, u16::MAX, u16::MAX, u16::MAX, u16::MAX]).into();
            let mut acc = _mm256_setzero_si256();
            let mut row = 0;
            while row < h {
                if let (Some(x), Some(y)) = (
                    planes[0]
                        .get(row * strides[0]..)
                        .and_then(<[u16]>::first_chunk::<16>),
                    planes[1]
                        .get(row * strides[1]..)
                        .and_then(<[u16]>::first_chunk::<16>),
                ) {
                    let vx: __m256i = u16x16::load_array_ref(t, x).into();
                    let vy: __m256i = u16x16::load_array_ref(t, y).into();
                    let mut diff =
                        _mm256_sub_epi16(_mm256_max_epu16(vx, vy), _mm256_min_epu16(vx, vy));
                    if w == 12 {
                        diff = _mm256_and_si256(diff, mask12);
                    }
                    let lo = _mm256_cvtepu16_epi32(_mm256_castsi256_si128(diff));
                    let hi = _mm256_cvtepu16_epi32(_mm256_extracti128_si256::<1>(diff));
                    acc = _mm256_add_epi32(acc, _mm256_add_epi32(lo, hi));
                }
                if w == 20
                    && let (Some(x), Some(y)) = (
                        planes[0]
                            .get(row * strides[0] + 12..)
                            .and_then(<[u16]>::first_chunk::<8>),
                        planes[1]
                            .get(row * strides[1] + 12..)
                            .and_then(<[u16]>::first_chunk::<8>),
                    )
                {
                    let vx: __m128i = u16x8::load_array_ref(t, x).into();
                    let vy: __m128i = u16x8::load_array_ref(t, y).into();
                    let diff = _mm_and_si128(
                        _mm_sub_epi16(_mm_max_epu16(vx, vy), _mm_min_epu16(vx, vy)),
                        high4,
                    );
                    acc = _mm256_add_epi32(acc, _mm256_cvtepu16_epi32(diff));
                }
                row += 2;
            }
            u32x8::simd_from(t, acc).to_array().into_iter().sum()
        }
    }

    fearless_simd::kernel! {
        #[inline]
        pub(in crate::subpel_mc) fn search(
            t: Avx2,
            windows: [&[u8]; 2],
            geometry: [usize; 2],
            allow_center: bool,
        ) -> (i32, i32) {
            match geometry {
                [16, 12] => search16::<12, 256>(t, windows, allow_center),
                [16, _] => search16::<20, 384>(t, windows, allow_center),
                [_, 12] => search24::<12, 272, 384>(t, windows, allow_center),
                _ => search24::<20, 464, 576>(t, windows, allow_center),
            }
        }
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn fold(sum: __m256i) -> __m128i {
        let half = _mm_add_epi64(
            _mm256_castsi256_si128(sum),
            _mm256_extracti128_si256::<1>(sum),
        );
        _mm_add_epi64(half, _mm_unpackhi_epi64(half, half))
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn search16<const SAD_H: usize, const AREA: usize>(
        t: Avx2,
        [first, second]: [&[u8]; 2],
        allow_center: bool,
    ) -> (i32, i32) {
        let (Some(first), Some(second)) =
            (first.first_chunk::<AREA>(), second.first_chunk::<AREA>())
        else {
            return (0, 0);
        };
        let shifts: [__m256i; 5] = SHIFTS.map(|s| u8x32::load_array(t, s).into());
        let rows = |window: &[u8; AREA], dy: i32| -> [__m256i; 5] {
            core::array::from_fn(|pair| {
                if 4 * pair >= SAD_H {
                    return _mm256_setzero_si256();
                }
                let row = (2 + dy) as usize + 4 * pair;
                _mm256_set_m128i(
                    load16(t, window, (row + 2) * 16),
                    load16(t, window, row * 16),
                )
            })
        };
        let sad = |a: &[__m256i; 5], b: &[__m256i; 5], dx: i32| {
            let (left, right) = (shifts[(2 + dx) as usize], shifts[(2 - dx) as usize]);
            let mut sum = _mm256_setzero_si256();
            for (&a, &b) in a.iter().zip(b).take(SAD_H / 4) {
                let pair =
                    _mm256_sad_epu8(_mm256_shuffle_epi8(a, left), _mm256_shuffle_epi8(b, right));
                sum = _mm256_add_epi64(sum, pair);
            }
            sum
        };
        let centre = [rows(first, 0), rows(second, 0)];
        let mut best_sad = u32::MAX;
        if allow_center {
            let sad = _mm_cvtsi128_si32(fold(sad(&centre[0], &centre[1], 0))) as u32;
            best_sad = sad - (sad >> 3);
            if best_sad < (24 * SAD_H) as u32 {
                return (0, 0);
            }
        }
        let mut quarters = [_mm256_setzero_si256(); 6];
        macro_rules! row {
            ($dy:literal: $(($dx:literal, $q:literal, $sh:literal)),*) => {{
                let [a, b] = if $dy == 0 { centre } else { [rows(first, $dy), rows(second, -$dy)] };
                $(quarters[$q] = _mm256_add_epi64(quarters[$q], _mm256_slli_epi64::<$sh>(sad(&a, &b, $dx)));)*
            }};
        }
        row! { -2: (-2, 0, 0), (-1, 0, 16), (0, 0, 32), (1, 0, 48), (2, 1, 0) }
        row! { -1: (-2, 1, 16), (-1, 1, 32), (0, 1, 48), (1, 2, 0), (2, 2, 16) }
        row! { 0: (-2, 2, 32), (-1, 2, 48), (1, 3, 0), (2, 3, 16) }
        row! { 1: (-2, 3, 32), (-1, 3, 48), (0, 4, 0), (1, 4, 16), (2, 4, 32) }
        row! { 2: (-2, 4, 48), (-1, 5, 0), (0, 5, 16), (1, 5, 32), (2, 5, 48) }
        let mut best = None;
        for (group, pair) in quarters.as_chunks::<2>().0.iter().enumerate() {
            let sums = _mm256_add_epi64(
                _mm256_unpacklo_epi64(pair[0], pair[1]),
                _mm256_unpackhi_epi64(pair[0], pair[1]),
            );
            let fields = _mm_add_epi64(
                _mm256_castsi256_si128(sums),
                _mm256_extracti128_si256::<1>(sums),
            );
            let min = _mm_cvtsi128_si32(_mm_minpos_epu16(fields)) as u32;
            if min & 0xffff < best_sad {
                best_sad = min & 0xffff;
                best = Some(8 * group + (min >> 16 & 7) as usize);
            }
        }
        best.and_then(|index| super::REFINEMV_NEIGHBORS.get(index))
            .map_or((0, 0), |&(dy, dx)| (dx, dy))
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn search24<const SAD_H: usize, const SPAN: usize, const AREA: usize>(
        t: Avx2,
        [first, second]: [&[u8]; 2],
        allow_center: bool,
    ) -> (i32, i32) {
        const STRIDE: usize = 24;
        let (Some(first), Some(second)) =
            (first.first_chunk::<AREA>(), second.first_chunk::<AREA>())
        else {
            return (0, 0);
        };
        let mask: __m256i = u8x32::load_array(t, MASK_20).into();
        let sad = |dy: i32, dx: i32| {
            let start = |dy: i32, dx: i32| ((2 + dy) * STRIDE as i32 + 2 + dx) as usize;
            let (Some(left), Some(right)) = (
                first
                    .get(start(dy, dx)..)
                    .and_then(<[u8]>::first_chunk::<SPAN>),
                second
                    .get(start(-dy, -dx)..)
                    .and_then(<[u8]>::first_chunk::<SPAN>),
            ) else {
                return u32::MAX;
            };
            let mut sum = _mm256_setzero_si256();
            for row in (0..SAD_H).step_by(2) {
                sum = _mm256_add_epi64(
                    sum,
                    _mm256_sad_epu8(
                        _mm256_and_si256(load32(t, left, row * STRIDE), mask),
                        _mm256_and_si256(load32(t, right, row * STRIDE), mask),
                    ),
                );
            }
            _mm_cvtsi128_si64(fold(sum)) as u32
        };
        super::best_offset(
            || sad(0, 0),
            || super::REFINEMV_NEIGHBORS.map(|(dy, dx)| sad(dy, dx)),
            (2 * (STRIDE - 4) * SAD_H) as u32,
            allow_center,
        )
    }
}

pub(super) mod generic {
    use crate::subpel_mc::tip_overlap::bilinear_blend_rows;
    use crate::{BitDepth, ReconSample};
    use fearless_simd::{Simd, i16x8, i16x16, prelude::*, u8x16, u16x8, u16x16, u32x4, u64x2};

    const TAPS: [[[u8; 16]; 2]; 3] = [
        [
            [0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14],
            [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 14],
        ],
        [
            [0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14],
            [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
        ],
        [
            [0, 1, 2, 3, 4, 5, 6, 7, 7, 7, 7, 7, 7, 7, 7, 7],
            [1, 2, 3, 4, 5, 6, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7],
        ],
    ];

    #[expect(clippy::inline_always, reason = "per refine-MV unit search")]
    #[inline(always)]
    pub(super) fn load<S: Simd>(simd: S, bytes: &[u8], at: usize) -> u8x16<S> {
        bytes
            .get(at..)
            .and_then(<[u8]>::first_chunk::<16>)
            .map_or(u8x16::splat(simd, 0), |bytes| {
                u8x16::load_array_ref(simd, bytes)
            })
    }

    #[expect(clippy::inline_always, reason = "per refine-MV unit search")]
    #[inline(always)]
    fn blend<S: Simd>(simd: S, phase: u8, top: u16x8<S>, bottom: u16x8<S>) -> u16x8<S> {
        splot_core::in_scope!(simd, {
            let weights = (
                u16x8::splat(simd, 16 - u16::from(phase)),
                u16x8::splat(simd, u16::from(phase)),
            );
            (top * weights.0 + bottom * weights.1 + 128) >> 8
        })
    }

    #[inline(never)]
    pub(in crate::subpel_mc) fn window<S: Simd>(
        simd: S,
        source: &[u8],
        [origin, stride]: [usize; 2],
        [width, height]: [usize; 2],
        [h_phase, v_phase]: [u8; 2],
        output: &mut [u8],
    ) {
        let weights = (
            u8x16::splat(simd, 16 - h_phase),
            u8x16::splat(simd, h_phase),
        );
        let tables = TAPS.map(|pair| pair.map(|taps| u8x16::load_array(simd, taps)));
        let part = |bytes: u8x16<S>, [left, right]: [u8x16<S>; 2]| {
            let (l0, l1) = simd
                .swizzle_dyn_within_blocks_u8x16(bytes, left)
                .widening_mul(weights.0);
            let (r0, r1) = simd
                .swizzle_dyn_within_blocks_u8x16(bytes, right)
                .widening_mul(weights.1);
            (l0 + r0, l1 + r1)
        };
        let horizontal = |row: usize| -> [u16x8<S>; 3] {
            let at = origin + row * stride;
            if width == 24 {
                let (low, high) = part(load(simd, source, at), tables[1]);
                [low, high, part(load(simd, source, at + 15), tables[2]).0]
            } else {
                let (low, high) = part(load(simd, source, at), tables[0]);
                [low, high, low]
            }
        };
        let mut write = |row: usize, top: [u16x8<S>; 3], bottom: [u16x8<S>; 3]| {
            let [low, high, tail] =
                [0, 1, 2].map(|part| blend(simd, v_phase, top[part], bottom[part]));
            let Some(line) = output.get_mut(row * width..(row + 1) * width) else {
                return;
            };
            if let Some(slot) = line.first_chunk_mut::<16>() {
                simd.narrow_u16x8(low, high).store_array(slot);
            }
            if width == 24
                && let Some(slot) = line.last_chunk_mut::<8>()
            {
                *slot = simd.narrow_u16x8(tail, tail).bitcast::<u64x2<S>>()[0].to_le_bytes();
            }
        };
        let mut top = horizontal(0);
        write(0, top, top);
        for row in 1..height - 1 {
            let bottom = horizontal(row);
            write(row, top, bottom);
            top = bottom;
        }
    }

    #[inline(never)]
    pub(in crate::subpel_mc) fn block<S: Simd, T: ReconSample>(
        simd: S,
        source: &[T],
        ([origin, source_stride], [w, h]): ([usize; 2], [usize; 2]),
        [h_phase, v_phase]: [u8; 2],
        output: &mut [u16],
        stride: usize,
    ) {
        splot_core::in_scope!(simd, {
            let weights = (
                u8x16::splat(simd, 16 - h_phase),
                u8x16::splat(simd, h_phase),
            );
            for column in (0..w).step_by(8) {
                let horizontal = |row: usize| {
                    splot_core::in_scope!(simd, {
                        let at = origin + column + row * source_stride;
                        if let Some(source) = T::u8_slice(source) {
                            let bytes = load(simd, source, at);
                            return bytes.widening_mul(weights.0).0
                                + bytes.slide::<1>(bytes).widening_mul(weights.1).0;
                        }
                        let words = T::u16_slice(source).and_then(|s| s.get(at..at + 9));
                        let lanes = |tap: usize| {
                            words
                                .and_then(|w| w.get(tap..)?.first_chunk())
                                .map_or(u16x8::splat(simd, 0), |l| u16x8::load_array_ref(simd, l))
                        };
                        lanes(0) * (16 - u16::from(h_phase)) + lanes(1) * u16::from(h_phase)
                    })
                };
                let mut top = horizontal(0);
                for row in 0..h {
                    let bottom = horizontal(row + 1);
                    let at = row * stride + column;
                    if let Some(slot) = output.get_mut(at..).and_then(<[u16]>::first_chunk_mut::<8>)
                    {
                        bilinear_blend_rows::<S, T>(top, bottom, u16::from(v_phase))
                            .store_array(slot);
                    }
                    top = bottom;
                }
            }
        });
    }

    #[inline(never)]
    pub(in crate::subpel_mc) fn search<S: Simd>(
        simd: S,
        [first, second]: [&[u8]; 2],
        [stride, sad_h]: [usize; 2],
        allow_center: bool,
    ) -> (i32, i32) {
        let sad = |dy: i32, dx: i32| {
            let start = |dy: i32, dx: i32| ((2 + dy) * stride as i32 + 2 + dx) as usize;
            area_sad(
                simd,
                [first, second],
                [start(dy, dx), start(-dy, -dx)],
                [stride; 2],
                [stride - 4, sad_h],
            )
        };
        super::best_offset(
            || sad(0, 0),
            || super::REFINEMV_NEIGHBORS.map(|(dy, dx)| sad(dy, dx)),
            (2 * (stride - 4) * sad_h) as u32,
            allow_center,
        )
    }

    #[expect(clippy::inline_always, reason = "per refine-MV unit search")]
    #[inline(always)]
    fn add_abs_diff_u16x8<S: Simd>(acc: u16x8<S>, x: u16x8<S>, y: u16x8<S>) -> u16x8<S> {
        #[cfg(target_arch = "aarch64")]
        if let Some(neon) = acc.simd.level().as_neon() {
            let sum =
                super::neon::add_abs_diff_u16(neon, acc.to_array(), x.to_array(), y.to_array());
            return u16x8::load_array(acc.simd, sum);
        }
        acc + (x - y).bitcast::<i16x8<S>>().abs().bitcast::<u16x8<S>>()
    }

    #[expect(clippy::inline_always, reason = "per refine-MV unit search")]
    #[inline(always)]
    fn add_abs_diff_u16x16<S: Simd>(acc: u16x16<S>, x: u16x16<S>, y: u16x16<S>) -> u16x16<S> {
        #[cfg(target_arch = "aarch64")]
        if acc.simd.level().as_neon().is_some() {
            let ((acc0, acc1), (x0, x1), (y0, y1)) = (acc.split(), x.split(), y.split());
            return add_abs_diff_u16x8(acc0, x0, y0).combine(add_abs_diff_u16x8(acc1, x1, y1));
        }
        acc + (x - y).bitcast::<i16x16<S>>().abs().bitcast::<u16x16<S>>()
    }

    #[expect(clippy::inline_always, reason = "per refine-MV unit search")]
    #[inline(always)]
    fn sad_u16<S: Simd, const STRIDE: usize, const SAD_H: usize, const AREA: usize>(
        simd: S,
        [first, second]: [&[u16; AREA]; 2],
        (dy, dx): (i32, i32),
    ) -> u32 {
        let span = const {
            assert!(
                3 * SAD_H.div_ceil(2) * BitDepth::Ten.max_sample() as usize <= i16::MAX as usize
            );
            let last_load_end = if STRIDE == 16 { 16 } else { 20 };
            let span = (SAD_H - 2) * STRIDE + last_load_end;

            assert!(4 * STRIDE + 4 + span <= AREA);
            span
        };
        let high = u16x8::load_array(simd, [0, 0, 0, 0, u16::MAX, u16::MAX, u16::MAX, u16::MAX]);
        let start = |dy: i32, dx: i32| ((2 + dy) * STRIDE as i32 + 2 + dx) as usize;
        let (a, b) = (start(dy, dx), start(-dy, -dx));
        let (a, b) = (&first[a..a + span], &second[b..b + span]);
        let mut head = u16x16::splat(simd, 0);
        let mut tail = u16x8::splat(simd, 0);
        for row in (0..SAD_H).step_by(2) {
            let at = row * STRIDE;
            let x = u16x16::from_slice(simd, &a[at..at + 16]);
            let y = u16x16::from_slice(simd, &b[at..at + 16]);
            head = add_abs_diff_u16x16(head, x, y);
            if STRIDE == 24 {
                let x = u16x8::from_slice(simd, &a[at + 12..at + 20]);
                let y = u16x8::from_slice(simd, &b[at + 12..at + 20]);
                tail = add_abs_diff_u16x8(tail, x, y);
            }
        }

        let (lo, mut hi) = head.split();
        if STRIDE == 16 {
            hi &= !high;
        }

        let sum = lo + hi + (tail & high);
        #[cfg(target_arch = "aarch64")]
        if let Some(neon) = simd.level().as_neon() {
            return super::neon::sum_u16x8(neon, sum.to_array());
        }
        sum.bitcast::<i16x8<S>>()
            .pairwise_dot_product(i16x8::splat(simd, 1))
            .reduce_sum() as u32
    }

    #[inline]
    pub(in crate::subpel_mc) fn search_u16<
        S: Simd,
        const STRIDE: usize,
        const SAD_H: usize,
        const AREA: usize,
    >(
        simd: S,
        [first, second]: [&[u16]; 2],
        centre: Option<u32>,
        shift: u32,
    ) -> (i32, i32) {
        let (Some(first), Some(second)) =
            (first.first_chunk::<AREA>(), second.first_chunk::<AREA>())
        else {
            return (0, 0);
        };
        let sad = {
            #[inline(always)]
            |offset| sad_u16::<S, STRIDE, SAD_H, AREA>(simd, [first, second], offset) >> shift
        };
        super::best_offset(
            #[inline(always)]
            || centre.unwrap_or_default(),
            #[inline(always)]
            || {
                splot_core::simd::lanes_from_fn(
                    #[inline(always)]
                    |k| sad(super::REFINEMV_NEIGHBORS[k]),
                )
            },
            (2 * (STRIDE - 4) * SAD_H) as u32,
            centre.is_some(),
        )
    }

    #[cfg(target_arch = "x86_64")]
    fearless_simd::kernel! {
        #[inline]
        fn sad_bytes(t: Sse2, x: [u8; 16], y: [u8; 16]) -> [u64; 2] {
            use core::arch::x86_64::_mm_sad_epu8;
            u64x2::simd_from(t, _mm_sad_epu8(u8x16::load_array(t, x).into(), u8x16::load_array(t, y).into())).to_array()
        }
    }

    #[expect(
        clippy::inline_always,
        reason = "keep the centre SAD in the caller's SIMD scope"
    )]
    #[inline(always)]
    pub(in crate::subpel_mc) fn centre_sad<
        S: Simd,
        const STRIDE: usize,
        const SAD_H: usize,
        const AREA: usize,
    >(
        simd: S,
        [first, second]: [&[u16]; 2],
    ) -> Option<u32> {
        Some(sad_u16::<S, STRIDE, SAD_H, AREA>(
            simd,
            [first.first_chunk::<AREA>()?, second.first_chunk::<AREA>()?],
            (0, 0),
        ))
    }

    #[expect(clippy::inline_always, reason = "per refine-MV unit search")]
    #[inline(always)]
    pub(in crate::subpel_mc) fn area_sad_u16<S: Simd>(
        simd: S,
        planes: [&[u16]; 2],
        strides: [usize; 2],
        [w, h]: [usize; 2],
    ) -> u32 {
        #[cfg(target_arch = "aarch64")]
        if let Some(neon) = simd.level().as_neon() {
            return super::neon::area_sad_u16(neon, planes, strides, [w, h]);
        }
        let high = u16x8::load_array(simd, [0, 0, 0, 0, u16::MAX, u16::MAX, u16::MAX, u16::MAX]);
        let mut sum = u32x4::splat(simd, 0);
        for row in (0..h).step_by(2) {
            let diff = |at: usize| {
                let [x, y] = [0, 1].map(|k| {
                    planes[k]
                        .get(row * strides[k] + at..)
                        .and_then(<[u16]>::first_chunk)
                        .map_or(u16x8::splat(simd, 0), |s| u16x8::load_array_ref(simd, s))
                });
                x.max(y) - x.min(y)
            };
            let mut add = |lanes: u16x8<S>| {
                let (lo, hi) = lanes.widen();
                sum += lo + hi;
            };
            add(diff(0));
            if w == 20 {
                add(diff(8));
            }
            add(diff(w - 8) & high);
        }
        sum.reduce_sum()
    }

    #[expect(clippy::inline_always, reason = "per refine-MV unit search")]
    #[inline(always)]
    pub(in crate::subpel_mc) fn area_sad<S: Simd>(
        simd: S,
        planes: [&[u8]; 2],
        starts: [usize; 2],
        strides: [usize; 2],
        [w, h]: [usize; 2],
    ) -> u32 {
        let (low, high, all) = (
            u8x16::load_array(simd, super::MASK_12_16),
            u8x16::load_array(simd, super::MASK_HIGH4_16),
            u8x16::splat(simd, u8::MAX),
        );
        let samples = |row: usize, at: usize| {
            [0, 1].map(|k| load(simd, planes[k], starts[k] + row * strides[k] + at))
        };
        #[cfg(target_arch = "x86_64")]
        if let fearless_simd::Level::Sse2(t) = simd.level() {
            let mut sum = u64x2::splat(simd, 0);
            for row in (0..h).step_by(2) {
                let add = |at: usize, mask: u8x16<S>| {
                    let [x, y] = samples(row, at).map(|p| (p & mask).to_array());
                    u64x2::load_array(simd, sad_bytes(t, x, y))
                };
                sum += if w == 12 {
                    add(0, low)
                } else {
                    add(0, all) + add(4, high)
                };
            }
            return sum.reduce_sum() as u32;
        }
        let mut sum = u16x8::splat(simd, 0);
        for row in (0..h).step_by(2) {
            let mut add = |at: usize, mask: u8x16<S>| {
                let [x, y] = samples(row, at);
                let (lo, hi) = simd.widen_u8x16((x.max(y) - x.min(y)) & mask);
                sum = sum + lo + hi;
            };
            if w == 12 {
                add(0, low);
            } else {
                add(0, all);
                add(4, high);
            }
        }
        sum.to_array().into_iter().map(u32::from).sum()
    }
}

#[cfg(target_arch = "aarch64")]
pub(super) mod neon {
    use super::generic::load;
    use core::arch::aarch64::{
        uint8x16_t, uint16x8_t, vabdq_u8, vaddlvq_u16, vandq_u8, vdupq_n_u8, vdupq_n_u16,
        vget_low_u8, vmlal_high_u8, vmlal_u8, vmull_high_u8, vmull_u8, vmulq_u16, vpadalq_u8,
        vqtbl1q_u8, vraddhn_high_u16, vraddhn_u16,
    };
    use fearless_simd::{Neon, SimdBase, SimdFrom, u8x16, u16x8};

    fearless_simd::kernel! {
        #[inline(always)]
        pub(super) fn sum_u16x8(t: Neon, sum: [u16; 8]) -> u32 {
            use core::arch::aarch64::vaddlvq_u16;
            vaddlvq_u16(u16x8::load_array(t, sum).into())
        }
    }

    fearless_simd::kernel! {
        #[inline]
        pub(super) fn area_sad_u16(t: Neon, planes: [&[u16]; 2], strides: [usize; 2], size: [usize; 2]) -> u32 {
            use core::arch::aarch64::{vabaq_u16, vandq_u16};
            let ([w, h], mut sum) = (size, vdupq_n_u16(0));
            let high: uint16x8_t = u16x8::load_array(t, [0, 0, 0, 0, u16::MAX, u16::MAX, u16::MAX, u16::MAX]).into();
            for row in (0..h).step_by(2) {
                let ld = |k: usize, at: usize| -> uint16x8_t {
                    planes[k].get(row * strides[k] + at..).and_then(<[u16]>::first_chunk)
                        .map_or(vdupq_n_u16(0), |s| u16x8::load_array_ref(t, s).into())
                };
                sum = vabaq_u16(sum, ld(0, 0), ld(1, 0));
                if w == 20 { sum = vabaq_u16(sum, ld(0, 8), ld(1, 8)); }
                sum = vabaq_u16(sum, vandq_u16(ld(0, w - 8), high), vandq_u16(ld(1, w - 8), high));
            }
            vaddlvq_u16(sum)
        }
    }

    fearless_simd::kernel! {
        #[inline(always)]
        pub(super) fn add_abs_diff_u16(t: Neon, acc: [u16; 8], x: [u16; 8], y: [u16; 8]) -> [u16; 8] {
            use core::arch::aarch64::vabaq_u16;
            let [acc, x, y] = [acc, x, y].map(|lanes| u16x8::load_array(t, lanes).into());
            u16x8::<Neon>::simd_from(t, vabaq_u16(acc, x, y)).to_array()
        }
    }

    const TAPS: [[u8; 16]; 3] = [
        [0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14],
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 14],
        [7, 8, 9, 10, 11, 12, 13, 14, 8, 9, 10, 11, 12, 13, 14, 14],
    ];

    fearless_simd::kernel! {
        #[inline]
        pub(in crate::subpel_mc) fn window(t: Neon, source: &[u8], at: [usize; 2], size: [usize; 2], phases: [u8; 2], output: &mut [u8]) {
            match size {
                [16, 16] => window_for::<16, 16, 256>(t, source, at, phases, output),
                [16, _] => window_for::<16, 24, 384>(t, source, at, phases, output),
                [_, 16] => window_for::<24, 16, 384>(t, source, at, phases, output),
                _ => window_for::<24, 24, 576>(t, source, at, phases, output),
            };
        }
    }

    #[inline]
    #[target_feature(enable = "neon")]
    fn window_for<const W: usize, const H: usize, const N: usize>(
        t: Neon,
        source: &[u8],
        [origin, stride]: [usize; 2],
        [h_phase, v_phase]: [u8; 2],
        output: &mut [u8],
    ) -> Option<()> {
        let rows = output.first_chunk_mut::<N>()?.as_chunks_mut::<W>().0;
        let taps: [uint8x16_t; 3] = TAPS.map(|taps| u8x16::load_array(t, taps).into());
        let bytes = |row: usize| source.get(origin + row * stride..)?.first_chunk::<W>();
        let lanes = |bytes: &[u8; W], at: usize| -> Option<uint8x16_t> {
            Some(u8x16::load_array_ref(t, bytes.get(at..)?.first_chunk::<16>()?).into())
        };
        let mut store = |row: usize, at: usize, lanes: uint8x16_t| {
            if let Some(slot) = rows.get_mut(row)?.get_mut(at..)?.first_chunk_mut::<16>() {
                u8x16::simd_from(t, lanes).store_array(slot);
            }
            Some(())
        };
        let (left, right) = (vdupq_n_u8(16 - h_phase), vdupq_n_u8(h_phase));
        let weights = (
            vdupq_n_u16(16 - u16::from(v_phase)),
            vdupq_n_u16(u16::from(v_phase)),
        );
        let products = |row: usize| -> Option<[[uint16x8_t; 3]; 2]> {
            let bytes = bytes(row)?;
            let low = lanes(bytes, 0)?;
            let (l, r) = (
                vqtbl1q_u8(low, taps[0]),
                if W == 24 {
                    low
                } else {
                    vqtbl1q_u8(low, taps[1])
                },
            );
            let tail = if W == 24 {
                vqtbl1q_u8(lanes(bytes, 8)?, taps[2])
            } else {
                l
            };
            let horizontal = [
                vmlal_u8(
                    vmull_u8(vget_low_u8(l), vget_low_u8(left)),
                    vget_low_u8(r),
                    vget_low_u8(right),
                ),
                vmlal_high_u8(vmull_high_u8(l, left), r, right),
                vmlal_high_u8(vmull_u8(vget_low_u8(tail), vget_low_u8(left)), tail, right),
            ];
            Some(
                [weights.0, weights.1]
                    .map(|weight| horizontal.map(|lanes| vmulq_u16(lanes, weight))),
            )
        };
        let mut write =
            |row: usize, [top, _]: [[uint16x8_t; 3]; 2], [_, bottom]: [[uint16x8_t; 3]; 2]| {
                let narrow = |part: usize| vraddhn_u16(top[part], bottom[part]);
                store(row, 0, vraddhn_high_u16(narrow(0), top[1], bottom[1]))?;
                if W == 24 {
                    store(row, 8, vraddhn_high_u16(narrow(1), top[2], bottom[2]))?;
                }
                Some(())
            };
        let mut upper = products(0)?;
        write(0, upper, upper)?;
        for row in (1..H - 1).step_by(2) {
            let [middle, lower] = [products(row)?, products(row + 1)?];
            write(row, upper, middle)?;
            write(row + 1, middle, lower)?;
            upper = lower;
        }
        Some(())
    }

    fearless_simd::kernel! {
        #[inline]
        pub(in crate::subpel_mc) fn area_sad(t: Neon, planes: [&[u8]; 2], strides: [usize; 2], size: [usize; 2]) -> u32 {
            let ([w, h], mut sum) = (size, vdupq_n_u16(0));
            let mask12: uint8x16_t = u8x16::load_array(t, super::MASK_12_16).into();
            let mask_hi4: uint8x16_t = u8x16::load_array(t, super::MASK_HIGH4_16).into();
            for row in (0..h).step_by(2) {
                let diff = |at| vabdq_u8(load(t, planes[0], row * strides[0] + at).into(), load(t, planes[1], row * strides[1] + at).into());
                let d0 = diff(0);
                sum = if w == 12 { vpadalq_u8(sum, vandq_u8(d0, mask12)) } else { vpadalq_u8(vpadalq_u8(sum, d0), vandq_u8(diff(4), mask_hi4)) };
            }
            vaddlvq_u16(sum)
        }
    }

    fearless_simd::kernel! {
        #[inline]
        pub(in crate::subpel_mc) fn search(t: Neon, windows: [&[u8]; 2], geometry: [usize; 2], allow_center: bool) -> (i32, i32) {
            match geometry {
                [16, 12] => search_for::<16, 12, 256>(t, windows, allow_center),
                [16, _] => search_for::<16, 20, 384>(t, windows, allow_center),
                [_, 12] => search_for::<24, 12, 384>(t, windows, allow_center),
                _ => search_for::<24, 20, 576>(t, windows, allow_center),
            }
        }
    }

    /// Check the two start offsets once for the 16-byte loads that cross a row.
    /// Each lane sums the same pair of columns, so one final mask removes the unused pairs.
    #[inline]
    #[target_feature(enable = "neon")]
    fn search_for<const STRIDE: usize, const SAD_H: usize, const AREA: usize>(
        t: Neon,
        [first, second]: [&[u8]; 2],
        allow_center: bool,
    ) -> (i32, i32) {
        use core::arch::aarch64::{vaddq_u16, vandq_u16, vbicq_u16, vreinterpretq_u16_u8};
        let (Some(first), Some(second)) =
            (first.first_chunk::<AREA>(), second.first_chunk::<AREA>())
        else {
            return (0, 0);
        };
        let low = vreinterpretq_u16_u8(u8x16::load_array(t, super::MASK_12_16).into());
        let sad = |dy: i32, dx: i32| -> u32 {
            let start = |dy: i32, dx: i32| ((2 + dy) * STRIDE as i32 + 2 + dx) as usize;
            let (a, b) = (start(dy, dx), start(-dy, -dx));
            if STRIDE == 16 && (a > 4 * STRIDE + 4 || b > 4 * STRIDE + 4) {
                return u32::MAX;
            }
            let diff = |at: usize| {
                vabdq_u8(
                    load(t, first, a + at).into(),
                    load(t, second, b + at).into(),
                )
            };
            let (mut sum, mut tail) = (vdupq_n_u16(0), vdupq_n_u16(0));
            for row in (0..SAD_H).step_by(2) {
                let at = row * STRIDE;
                sum = vpadalq_u8(sum, diff(at));
                if STRIDE == 24 {
                    tail = vpadalq_u8(tail, diff(at + 4));
                }
            }
            vaddlvq_u16(if STRIDE == 16 {
                vandq_u16(sum, low)
            } else {
                vaddq_u16(sum, vbicq_u16(tail, low))
            })
        };
        super::best_offset(
            || sad(0, 0),
            || super::REFINEMV_NEIGHBORS.map(|(dy, dx)| sad(dy, dx)),
            (2 * (STRIDE - 4) * SAD_H) as u32,
            allow_center,
        )
    }
}
