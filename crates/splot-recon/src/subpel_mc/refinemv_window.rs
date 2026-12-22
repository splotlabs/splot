// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The § 7.13.3.6 refine-MV search of one unit in one call: the § 7.13.3.18 bilinear search windows of both references under any § 7.13.3.5 clip bounds, then the SAD search on them, the windows left for optical flow.

use super::search_window;
use super::*;

/// The samples of the largest search window, `(16 + 8) x (16 + 8)`.
pub const REFINEMV_SEARCH_AREA: usize = 24 * 24;

/// An unscaled reference luma plane prepared for § 7.13.3.6 search windows.
#[derive(Clone, Copy, Debug)]
pub struct SearchPlane<'a, T: ReconSample> {
    pub(super) view: &'a PlaneSlice<'a, T>,
    last: [i32; 2],
    pub(super) end: [i32; 2],
}

impl<'a, T: ReconSample> SearchPlane<'a, T> {
    /// Prepares `view`, whose last reference column and row are `last`.
    #[must_use]
    #[inline]
    pub fn new(view: &'a PlaneSlice<'a, T>, last: [i32; 2]) -> Self {
        Self {
            view,
            last,
            end: [
                (view.width() as i32).min(last[0] + 1),
                (view.readable_rows() as i32).min(last[1] + 1),
            ],
        }
    }

    /// The samples from the full-sample column and row `[x, y]` on and their stride, unless the plane lacks a sample of the `[w, h]` area there.
    #[must_use]
    #[inline]
    pub fn area(&self, [x, y]: [i32; 2], [w, h]: [usize; 2]) -> Option<(&'a [T], usize)> {
        let [columns, rows] = self.end;
        if x < 0 || y < 0 || x + w as i32 > columns || y + h as i32 > rows {
            return None;
        }
        let stride = self.view.stride_samples();
        Some((
            self.view
                .samples()
                .get(y as usize * stride + x as usize..)?,
            stride,
        ))
    }

    /// The parameters of the `size` window at `start`, unless the plane lacks its samples.
    pub(super) fn params(
        &self,
        start: [i32; 2],
        size: [usize; 2],
        bit_depth: BitDepth,
    ) -> Option<SubpelPredictParams> {
        let clip = |axis: usize, off: i32| ((start[axis] >> 4) + off).max(0).min(self.last[axis]);
        let params = SubpelPredictParams {
            interp: InterpolationFilter::Bilinear,
            w: size[0],
            h: size[1],
            start_x: start[0] << 6,
            start_y: start[1] << 6,
            step_x: 1 << SCALE_SUBPEL_BITS,
            step_y: 1 << SCALE_SUBPEL_BITS,
            first_x: clip(0, 1),
            first_y: clip(1, 1),
            last_x: clip(0, size[0] as i32 - 1),
            last_y: clip(1, size[1] as i32 - 1),
            bit_depth,
        };
        ((params.last_x as usize) < self.view.width()
            && (params.last_y as usize) < self.view.readable_rows()
            && u32::try_from(self.view.samples().len()).is_ok())
        .then_some(params)
    }
}

/// Builds the bilinear § 7.13.3.6 search windows of one refine-MV unit of both references, each from its first column and row in 1/16 samples, and runs the SAD search on them using caller-selected `backend`. With `allow_center`, `u16` windows already hold the prediction of their centre, all but the outer two rows and columns.
#[must_use]
#[inline]
pub fn refinemv_search_windows_with<T: ReconSample, P: ReconSample>(
    backend: SimdBackend,
    planes: [&SearchPlane<'_, T>; 2],
    starts: [[i32; 2]; 2],
    size: [usize; 2],
    allow_center: bool,
    bit_depth: BitDepth,
    [first, second]: [&mut [P; REFINEMV_SEARCH_AREA]; 2],
) -> Option<(i32, i32)> {
    if !matches!(size, [16 | 24, 16 | 24])
        || (P::u8_slice(&[]).is_some() && bit_depth != BitDepth::Eight)
    {
        return None;
    }
    let geometry = [size[0], size[1] - 4];
    if let (Some(a), Some(b)) = (
        P::u8_slice_mut(&mut first[..]),
        P::u8_slice_mut(&mut second[..]),
    ) {
        search_window::bilinear_window_u8(backend, planes[0], starts[0], size, a)?;
        search_window::bilinear_window_u8(backend, planes[1], starts[1], size, b)?;
        return Some(search_bytes(backend, [a, b], geometry, allow_center));
    }
    let shift = u32::from(bit_depth.bits().saturating_sub(8));
    let mut centre = None;
    if allow_center {
        let words = [P::u16_slice(&first[..])?, P::u16_slice(&second[..])?];
        let sad = centre_sad(backend, words, geometry)? >> shift;
        if sad - (sad >> 3) < (2 * (geometry[0] - 4) * geometry[1]) as u32 {
            return Some((0, 0));
        }
        centre = Some(sad);
    }
    predict_words(backend, planes[0], starts[0], size, bit_depth, first)?;
    predict_words(backend, planes[1], starts[1], size, bit_depth, second)?;
    let words = [P::u16_slice(&first[..])?, P::u16_slice(&second[..])?];
    Some(search_words(backend, words, geometry, centre, shift))
}

/// [`refinemv_search_windows_with`] using caller-selected `kernels`.
#[doc(hidden)]
#[must_use]
#[expect(clippy::too_many_arguments)]
#[inline]
pub fn refinemv_search_windows_with_kernels<T: ReconSample, P: ReconSample>(
    backend: SimdBackend,
    kernels: crate::KernelSelection,
    planes: [&SearchPlane<'_, T>; 2],
    starts: [[i32; 2]; 2],
    size: [usize; 2],
    allow_center: bool,
    bit_depth: BitDepth,
    [first, second]: [&mut [P; REFINEMV_SEARCH_AREA]; 2],
) -> Option<(i32, i32)> {
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = kernels.avx512_v4()
        && matches!(size, [16 | 24, 16 | 24])
        && bit_depth == BitDepth::Eight
        && let (Some(a), Some(b)) = (
            P::u8_slice_mut(&mut first[..]),
            P::u8_slice_mut(&mut second[..]),
        )
    {
        let mut wins = [a, b];
        return search_windows_u8_v4(backend, v4, &planes, &starts, size, allow_center, &mut wins);
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = kernels;
    refinemv_search_windows_with(
        backend,
        planes,
        starts,
        size,
        allow_center,
        bit_depth,
        [first, second],
    )
}

#[inline(never)]
fn predict_words<T: ReconSample, P: ReconSample>(
    backend: SimdBackend,
    plane: &SearchPlane<'_, T>,
    start: [i32; 2],
    size: [usize; 2],
    bit_depth: BitDepth,
    window: &mut [P],
) -> Option<()> {
    let [x, y] = start.map(|start| start >> 4);
    if x >= 0
        && y >= -1
        && x + size[0] as i32 <= plane.end[0]
        && y + size[1] as i32 <= plane.end[1]
        && let Some(output) = P::u16_slice_mut(window)
        && let Some(samples) = T::u16_slice(plane.view.samples())
    {
        let stride = plane.view.stride_samples();
        let source = (
            samples.get((y + 1) as usize * stride + x as usize..)?,
            stride,
        );
        let phases = start.map(|start| (start & SUBPEL_MASK) as u16);
        let output = output.get_mut(..size[0] * (size[1] - 1))?;
        let done = splot_core::with_simd!(backend, simd => if size[0] == 16 {
            generic::unclamped::<_, 16>(simd, source, phases, output)
        } else {
            generic::unclamped::<_, 24>(simd, source, phases, output)
        });
        if done.is_some() {
            return done;
        }
    }
    let params = plane.params(start, size, bit_depth)?;
    predict_window(backend, plane.view, &params, window)
}

fn centre_sad(backend: SimdBackend, windows: [&[u16]; 2], geometry: [usize; 2]) -> Option<u32> {
    splot_core::with_simd!(backend, simd => match geometry {
        [16, 12] => search_window::generic::centre_sad::<_, 16, 12, 256>(simd, windows),
        [16, _] => search_window::generic::centre_sad::<_, 16, 20, 384>(simd, windows),
        [_, 12] => search_window::generic::centre_sad::<_, 24, 12, 384>(simd, windows),
        _ => search_window::generic::centre_sad::<_, 24, 20, 576>(simd, windows),
    })
}

fn search_words(
    backend: SimdBackend,
    windows: [&[u16]; 2],
    geometry: [usize; 2],
    centre: Option<u32>,
    shift: u32,
) -> (i32, i32) {
    splot_core::with_simd!(backend, simd => match geometry {
        [16, 12] => search_window::generic::search_u16::<_, 16, 12, 256>(simd, windows, centre, shift),
        [16, _] => search_window::generic::search_u16::<_, 16, 20, 384>(simd, windows, centre, shift),
        [_, 12] => search_window::generic::search_u16::<_, 24, 12, 384>(simd, windows, centre, shift),
        _ => search_window::generic::search_u16::<_, 24, 20, 576>(simd, windows, centre, shift),
    })
}

pub(super) fn search_bytes(
    backend: SimdBackend,
    windows: [&[u8]; 2],
    geometry: [usize; 2],
    allow_center: bool,
) -> (i32, i32) {
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = backend.avx2_token() {
        return search_window::avx2::search(t, windows, geometry, allow_center);
    }
    #[cfg(target_arch = "aarch64")]
    if let Some(t) = backend.neon_token() {
        return search_window::neon::search(t, windows, geometry, allow_center);
    }
    splot_core::with_simd!(
        backend,
        simd => search_window::generic::search(simd, windows, geometry, allow_center)
    )
}

#[cfg(target_arch = "x86_64")]
#[inline(never)]
fn search_windows_u8_v4<T: ReconSample>(
    backend: SimdBackend,
    v4: splot_core::simd::Avx512V4,
    planes: &[&SearchPlane<'_, T>; 2],
    starts: &[[i32; 2]; 2],
    size: [usize; 2],
    allow_center: bool,
    windows: &mut [&mut [u8]; 2],
) -> Option<(i32, i32)> {
    search_window::bilinear_window_u8_v4(backend, v4, planes[0], starts[0], size, windows[0])?;
    search_window::bilinear_window_u8_v4(backend, v4, planes[1], starts[1], size, windows[1])?;
    Some(search_bytes_v4(
        backend,
        v4,
        [windows[0], windows[1]],
        [size[0], size[1] - 4],
        allow_center,
    ))
}

#[cfg(target_arch = "x86_64")]
#[inline]
pub(super) fn search_bytes_v4(
    backend: SimdBackend,
    v4: splot_core::simd::Avx512V4,
    windows: [&[u8]; 2],
    geometry: [usize; 2],
    allow_center: bool,
) -> (i32, i32) {
    if geometry[0] == 16 {
        return crate::avx512_v4::refinemv_search_bytes(v4, windows, geometry, allow_center);
    }
    search_bytes(backend, windows, geometry, allow_center)
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Plan {
    pub(super) rows: [i32; 3],
    pub(super) stride: u32,
    pub(super) loads: [[i32; 2]; 3],
    pub(super) taps: [[[i8; 3]; 2]; 3],
    pub(super) phases: [u8; 2],
}

impl Plan {
    #[inline]
    pub(super) fn first_row(&self) -> u32 {
        let [y0, first, last] = self.rows;
        y0.max(first).min(last) as u32 * self.stride
    }

    #[expect(clippy::inline_always, reason = "per window row")]
    #[inline(always)]
    pub(super) fn next_row(&self, row: u32, i: usize) -> u32 {
        let [y0, first, last] = self.rows;
        let inside = ((i as i32 + y0 - first - 1) as u32) < (last - first) as u32;
        if inside { row + self.stride } else { row }
    }

    #[expect(clippy::inline_always, reason = "per window row")]
    #[inline(always)]
    pub(super) fn at(&self, row: u32, group: usize, tap: usize) -> u32 {
        row.wrapping_add_signed(self.loads[group][tap])
    }
}

#[expect(clippy::inline_always, reason = "per window row")]
#[inline(always)]
pub(super) fn lanes_at<T, const N: usize>(source: &[T], at: u32) -> Option<&[T; N]> {
    source.get(at as usize..)?.first_chunk::<N>()
}

#[inline]
pub(super) fn plan<T: ReconSample>(
    view: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
) -> Option<Plan> {
    let lanes = if T::u8_slice(&[]).is_some() { 16 } else { 8 };
    let [x0, y0] = [params.start_x, params.start_y].map(|start| start >> SCALE_SUBPEL_BITS);
    let [first_x, first_y, last_x, last_y] = params.bounds();
    let (w, h) = (params.w as i32, params.h as i32);
    let column = |j: i32| (x0 + j).max(first_x).min(last_x);
    let row = |i: i32| i64::from((y0 + i).max(first_y).min(last_y)) * view.stride_samples() as i64;
    let (top, bottom) = (row(0), row(h));
    let room = view.samples().len() as i64 - i64::from(lanes) - bottom;
    let fit = |first: i32, last: i32| {
        let base = i64::from(first).min(room);
        (base > i64::from(last - lanes) && top + base >= 0).then_some(base as i32)
    };
    let tap = |group: i32, base: i32| {
        let near = |value: i32| (value - base).clamp(-64, 64) as i8;
        [near(x0 + 8 * group), near(first_x), near(last_x)]
    };
    let (mut loads, mut taps) = ([[0; 2]; 3], [[[0; 3]; 2]; 3]);
    if lanes == 16 {
        let low = fit(column(0), column(w.min(16)))?;
        let [a, lo, hi] = tap(0, low);
        (loads[0][0], loads[1][0]) = (low, low);
        (taps[0][0], taps[1][0]) = ([a, lo, hi], [a + 8, lo, hi]);
        if w == 24 {
            let high = fit(column(16), column(24))?;
            (loads[2][0], taps[2][0]) = (high, tap(2, high));
        }
    } else {
        for group in 0..params.w / 8 {
            for k in 0..2 {
                let first = 8 * group as i32 + k as i32;
                let base = fit(column(first), column(first + 7))?;
                (loads[group][k], taps[group][k]) = (base, tap(group as i32, base));
            }
        }
    }
    Some(Plan {
        rows: [y0, first_y, last_y],
        stride: view.stride_samples() as u32,
        loads,
        taps,
        phases: search_window::phases(params),
    })
}

#[inline(never)]
pub(super) fn predict_window<T: ReconSample, P: ReconSample>(
    backend: SimdBackend,
    view: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
    window: &mut [P],
) -> Option<()> {
    let (plan, size) = (&plan(view, params)?, [params.w, params.h]);
    #[cfg(target_arch = "x86_64")]
    if let Some(tok) = backend.avx2_token()
        && let (Some(src), Some(dst)) =
            (T::u16_slice(view.samples()), P::u16_slice_mut(&mut *window))
    {
        avx2::window_u16(tok, src, plan, size, dst);
        return Some(());
    }
    splot_core::with_simd!(backend, simd => {
        generic::window(simd, view.samples(), plan, size, window);
    });
    Some(())
}

#[cfg(target_arch = "x86_64")]
mod avx2 {
    use core::arch::x86_64::*;

    use fearless_simd::{SimdBase as _, SimdFrom as _, u8x16, u16x8, u16x16};

    use super::{Plan, lanes_at};

    #[inline]
    fn word_shuf(tap: i8, [a, lo, hi]: [i8; 3]) -> [u8; 16] {
        let mut out = [0u8; 16];
        let mut lane = 0;
        while lane < 8 {
            let idx = ((lane as i8) + tap + a).clamp(lo, hi) as u8;
            out[2 * lane] = 2 * idx;
            out[2 * lane + 1] = 2 * idx + 1;
            lane += 1;
        }
        out
    }

    fearless_simd::kernel!(
        #[inline(never)]
        pub(super) fn window_u16(
            tok: Avx2,
            source: &[u16],
            plan: &Plan,
            size: [usize; 2],
            output: &mut [u16],
        ) {
            let [w, h] = size;
            let [h_phase, v_phase] = plan.phases.map(u16::from);
            let lw = _mm256_set1_epi16((16 - h_phase) as i16);
            let rw = _mm256_set1_epi16(h_phase as i16);
            let vw = _mm256_set1_epi16((v_phase << 11) as i16);
            let c8 = _mm256_set1_epi16(8);
            let shuf01_l = _mm256_set_m128i(
                u8x16::load_array(tok, word_shuf(0, plan.taps[1][0])).into(),
                u8x16::load_array(tok, word_shuf(0, plan.taps[0][0])).into(),
            );
            let shuf01_r = _mm256_set_m128i(
                u8x16::load_array(tok, word_shuf(1, plan.taps[1][1])).into(),
                u8x16::load_array(tok, word_shuf(1, plan.taps[0][1])).into(),
            );
            let load8 = |at: u32| -> __m128i {
                lanes_at::<u16, 8>(source, at).map_or(_mm_setzero_si128(), |c| {
                    u16x8::load_array_ref(tok, c).into()
                })
            };
            let horiz16 = |row: u32| -> __m256i {
                let l = _mm256_shuffle_epi8(
                    _mm256_set_m128i(load8(plan.at(row, 1, 0)), load8(plan.at(row, 0, 0))),
                    shuf01_l,
                );
                let r = _mm256_shuffle_epi8(
                    _mm256_set_m128i(load8(plan.at(row, 1, 1)), load8(plan.at(row, 0, 1))),
                    shuf01_r,
                );
                _mm256_add_epi16(_mm256_mullo_epi16(l, lw), _mm256_mullo_epi16(r, rw))
            };
            let blend16 = |top: __m256i, bot: __m256i| -> __m256i {
                let delta = _mm256_sub_epi16(bot, top);
                let scaled = _mm256_mulhi_epi16(_mm256_add_epi16(delta, delta), vw);
                _mm256_srli_epi16::<4>(_mm256_add_epi16(_mm256_add_epi16(top, scaled), c8))
            };
            let mut src_row = plan.first_row();
            let mut top01 = horiz16(src_row);
            if w == 16 {
                for row in 0..h - 1 {
                    let next = plan.next_row(src_row, row + 1);
                    let bot01 = if next == src_row {
                        top01
                    } else {
                        horiz16(next)
                    };
                    if let Some(slot) = output
                        .get_mut(row * 16..)
                        .and_then(<[u16]>::first_chunk_mut::<16>)
                    {
                        u16x16::simd_from(tok, blend16(top01, bot01)).store_array(slot);
                    }
                    src_row = next;
                    top01 = bot01;
                }
                return;
            }
            let lw128 = _mm256_castsi256_si128(lw);
            let rw128 = _mm256_castsi256_si128(rw);
            let vw128 = _mm256_castsi256_si128(vw);
            let c8_128 = _mm256_castsi256_si128(c8);
            let shuf2_l: __m128i = u8x16::load_array(tok, word_shuf(0, plan.taps[2][0])).into();
            let shuf2_r: __m128i = u8x16::load_array(tok, word_shuf(1, plan.taps[2][1])).into();
            let horiz8 = |row: u32| -> __m128i {
                let l = _mm_shuffle_epi8(load8(plan.at(row, 2, 0)), shuf2_l);
                let r = _mm_shuffle_epi8(load8(plan.at(row, 2, 1)), shuf2_r);
                _mm_add_epi16(_mm_mullo_epi16(l, lw128), _mm_mullo_epi16(r, rw128))
            };
            let mut top2 = horiz8(src_row);
            for row in 0..h - 1 {
                let next = plan.next_row(src_row, row + 1);
                let (bot01, bot2) = if next == src_row {
                    (top01, top2)
                } else {
                    (horiz16(next), horiz8(next))
                };
                if let Some(slot) = output
                    .get_mut(row * 24..)
                    .and_then(<[u16]>::first_chunk_mut::<16>)
                {
                    u16x16::simd_from(tok, blend16(top01, bot01)).store_array(slot);
                }
                let d2 = _mm_sub_epi16(bot2, top2);
                let s2 = _mm_mulhi_epi16(_mm_add_epi16(d2, d2), vw128);
                let b2 = _mm_srli_epi16::<4>(_mm_add_epi16(_mm_add_epi16(top2, s2), c8_128));
                if let Some(slot) = output
                    .get_mut(row * 24 + 16..)
                    .and_then(<[u16]>::first_chunk_mut::<8>)
                {
                    u16x8::simd_from(tok, b2).store_array(slot);
                }
                src_row = next;
                top01 = bot01;
                top2 = bot2;
            }
        }
    );
}

pub(super) mod generic {
    use super::super::tip_overlap::{bilinear_blend_rows, blend_word_rows};
    use super::{Plan, ReconSample};
    use fearless_simd::{Simd, i8x16, prelude::*, u8x16, u16x8, u16x16, u64x2};

    const BYTE_TAPS: [i8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 1, 2, 3, 4, 5, 6, 7, 8];

    const WORD_TAPS: [i8; 16] = [0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7];

    fn lanes<S: Simd>(simd: S, pattern: [i8; 16], [a, lo, hi]: [i8; 3]) -> i8x16<S> {
        (i8x16::load_array(simd, pattern) + a)
            .max(i8x16::splat(simd, lo))
            .min(i8x16::splat(simd, hi))
    }

    #[inline(never)]
    pub(in crate::subpel_mc) fn window<S: Simd, T: ReconSample, P: ReconSample>(
        simd: S,
        source: &[T],
        plan: &Plan,
        [w, h]: [usize; 2],
        output: &mut [P],
    ) {
        let [h_phase, v_phase] = plan.phases.map(u16::from);
        let groups = w / 8;
        if let Some(source) = T::u8_slice(source) {
            let indices: [u8x16<S>; 3] =
                core::array::from_fn(|group| lanes(simd, BYTE_TAPS, plan.taps[group][0]).bitcast());
            let weights = u8x16::load_array(
                simd,
                core::array::from_fn(|l| {
                    if l < 8 {
                        16 - h_phase as u8
                    } else {
                        h_phase as u8
                    }
                }),
            );
            let horizontal = |row: u32| -> [u16x8<S>; 3] {
                core::array::from_fn(|group| {
                    if group >= groups {
                        return u16x8::splat(simd, 0);
                    }
                    let bytes = super::lanes_at::<_, 16>(source, plan.at(row, group, 0))
                        .map_or(u8x16::splat(simd, 0), |b| u8x16::load_array_ref(simd, b));
                    #[cfg(target_arch = "x86_64")]
                    if let Some(t) = simd.level().as_avx2() {
                        use core::arch::x86_64::*;
                        use fearless_simd::SimdInto;
                        fearless_simd::kernel!(
                            #[inline]
                            fn horizontal_bytes(
                                _t: Avx2,
                                src: __m128i,
                                indices: __m128i,
                                phase: u16,
                            ) -> __m128i {
                                let pairs = _mm_setr_epi8(
                                    0, 8, 1, 9, 2, 10, 3, 11, 4, 12, 5, 13, 6, 14, 7, 15,
                                );
                                let input = _mm_shuffle_epi8(src, _mm_shuffle_epi8(indices, pairs));
                                _mm_maddubs_epi16(
                                    input,
                                    _mm_set1_epi16(((phase << 8) | (16 - phase)) as i16),
                                )
                            }
                        );
                        return horizontal_bytes(t, bytes.into(), indices[group].into(), h_phase)
                            .simd_into(simd);
                    }
                    let (left, right) = simd
                        .swizzle_dyn_within_blocks_u8x16(bytes, indices[group])
                        .widening_mul(weights);
                    left + right
                })
            };
            let blend = |top: u16x8<S>, bottom: u16x8<S>| {
                (top * (16 - v_phase) + bottom * v_phase + 128) >> 8
            };
            rows(plan, [groups, h], horizontal, blend, output);
            return;
        }
        let Some(source) = T::u16_slice(source) else {
            return;
        };
        let indices: [[u8x16<S>; 2]; 3] = core::array::from_fn(|group| {
            core::array::from_fn(|tap| {
                let pairs = lanes(
                    simd,
                    WORD_TAPS.map(|j| j + tap as i8),
                    plan.taps[group][tap],
                )
                .bitcast::<u8x16<S>>();
                let odd = u8x16::load_array(simd, core::array::from_fn(|lane| (lane % 2) as u8));
                (pairs + pairs) + odd
            })
        });
        let load = |at: u32| {
            super::lanes_at::<_, 8>(source, at)
                .map_or(u16x8::splat(simd, 0), |l| u16x8::load_array_ref(simd, l))
        };
        let horizontal = |row: u32| -> [u16x8<S>; 3] {
            core::array::from_fn(|group| {
                if group >= groups {
                    return u16x8::splat(simd, 0);
                }
                let [left, right] = [0, 1].map(|tap| {
                    let lanes = load(plan.at(row, group, tap)).bitcast::<u8x16<S>>();
                    simd.swizzle_dyn_within_blocks_u8x16(lanes, indices[group][tap])
                        .bitcast::<u16x8<S>>()
                });
                left * (16 - h_phase) + right * h_phase
            })
        };
        let blend =
            |top: u16x8<S>, bottom: u16x8<S>| bilinear_blend_rows::<S, u16>(top, bottom, v_phase);
        rows(plan, [groups, h], horizontal, blend, output);
    }

    /// The window of `W` columns whose samples all lie inside the plane, from `source` at its start column and the row below its start.
    #[inline(never)]
    pub(super) fn unclamped<S: Simd, const W: usize>(
        simd: S,
        (source, stride): (&[u16], usize),
        [h_phase, v_phase]: [u16; 2],
        output: &mut [u16],
    ) -> Option<()> {
        splot_core::in_scope!(simd, {
            let parts = W / 8 - 1;
            let lanes = u16x16::load_array(simd, core::array::from_fn(|lane| lane as u16));
            let (first, last) = (lanes.simd_eq(0), lanes.simd_eq(15));
            let horizontal = |line: &[u16]| -> Option<[u16x16<S>; 2]> {
                splot_core::in_scope!(simd, {
                    let line = line.get(..=W)?;
                    let mut filtered = [lanes; 2];
                    for (part, filtered) in filtered.iter_mut().enumerate().take(parts) {
                        let load = |at: usize| {
                            let lanes = line.get(8 * part + at..)?.first_chunk::<16>()?;
                            Some(u16x16::load_array_ref(simd, lanes))
                        };
                        let (mut left, mut right) = (load(0)?, load(1)?);
                        if part == 0 {
                            left = first.select(right, left);
                        }
                        if part + 1 == parts {
                            right = last.select(left, right);
                        }
                        *filtered = left * (16 - h_phase) + right * h_phase;
                    }
                    Some(filtered)
                })
            };
            let mut lines = source.chunks(stride);
            let mut top = horizontal(source)?;
            for row in output.as_chunks_mut::<W>().0 {
                let bottom = horizontal(lines.next()?)?;
                for part in 0..parts {
                    let slot = row.get_mut(8 * part..)?.first_chunk_mut::<16>()?;
                    blend_word_rows(top[part], bottom[part], v_phase).store_array(slot);
                }
                top = bottom;
            }
            Some(())
        })
    }

    #[expect(clippy::inline_always, reason = "per refine-MV window")]
    #[inline(always)]
    fn rows<S: Simd, P: ReconSample>(
        plan: &Plan,
        [groups, h]: [usize; 2],
        horizontal: impl Fn(u32) -> [u16x8<S>; 3],
        blend: impl Fn(u16x8<S>, u16x8<S>) -> u16x8<S>,
        output: &mut [P],
    ) {
        let width = 8 * groups;
        let mut source = plan.first_row();
        let mut top = horizontal(source);
        for row in 0..h - 1 {
            let next = plan.next_row(source, row + 1);
            let bottom = if next == source {
                top
            } else {
                horizontal(next)
            };
            let lanes = [0, 1, 2].map(|group| blend(top[group], bottom[group]));
            let Some(line) = output.get_mut(row * width..(row + 1) * width) else {
                return;
            };
            if let Some(line) = P::u8_slice_mut(line) {
                let simd = lanes[0].simd;
                if let Some(slot) = line.first_chunk_mut::<16>() {
                    simd.narrow_u16x8(lanes[0], lanes[1]).store_array(slot);
                }
                if groups == 3
                    && let Some(slot) = line.last_chunk_mut::<8>()
                {
                    let tail = simd.narrow_u16x8(lanes[2], lanes[2]);
                    *slot = tail.bitcast::<u64x2<S>>()[0].to_le_bytes();
                }
            } else if let Some(line) = P::u16_slice_mut(line) {
                for (slot, lanes) in line.as_chunks_mut::<8>().0.iter_mut().zip(lanes) {
                    lanes.store_array(slot);
                }
            }
            (source, top) = (next, bottom);
        }
    }
}
