// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::optflow::{
    LumaReference, fullpel_center_ends_search, initial_luma_prediction, search_windows,
};
use super::*;
use crate::prediction::inter::mv_scaling::PlaneScaling;
use crate::prediction::inter::read_mv::{MV_LOW, MV_UPP};
use fearless_simd::{Bytes, Simd, SimdBase, SimdWiden, i16x16, u8x16, u16x8, u16x16, u64x2};

const REFINEMV_UNIT_SIZE: usize = 16;
pub(super) const TIP_PREDICTION_SIZE: usize = 16;
pub(super) const TIP_PREDICTION_AREA: usize = TIP_PREDICTION_SIZE * TIP_PREDICTION_SIZE;

#[derive(Debug)]
pub(crate) struct TipSearchScratch {
    pub(super) predictions: SearchSamples,
    pub(super) windows: SearchBytes,
}

impl Default for TipSearchScratch {
    fn default() -> Self {
        Self {
            predictions: [[0; SEARCH_AREA]; 2],
            windows: [[0; SEARCH_AREA]; 2],
        }
    }
}
pub(super) const SEARCH_PADDING: i32 = 4 * 8;
use splot_recon::REFINEMV_NEIGHBORS as SEARCH_NEIGHBORS;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ReferenceAreaBounds {
    pub(super) first_x: i32,
    pub(super) first_y: i32,
    pub(super) last_x: i32,
    pub(super) last_y: i32,
}

#[inline]
pub(super) fn scaled_area_bounds(
    [plane_x, plane_y]: [i32; 2],
    [width, height]: [usize; 2],
    candidate: MotionVector,
    scaling: &PlaneScaling,
) -> ReferenceAreaBounds {
    let x_padding = if width == 4 { (1, 2) } else { (3, 4) };
    let y_padding = if height == 4 { (1, 2) } else { (3, 4) };
    let scaling = scaling.with_mv(plane_x, plane_y, candidate.row, candidate.col, 0, 0);
    let last_x = scaling.start_x + scaling.step_x * width.saturating_sub(1) as i32;
    let last_y = scaling.start_y + scaling.step_y * height.saturating_sub(1) as i32;
    ReferenceAreaBounds {
        first_x: ((scaling.start_x >> 10) - x_padding.0).clamp(0, scaling.last_x),
        first_y: ((scaling.start_y >> 10) - y_padding.0).clamp(0, scaling.last_y),
        last_x: ((last_x >> 10) + x_padding.1).clamp(0, scaling.last_x),
        last_y: ((last_y >> 10) + y_padding.1).clamp(0, scaling.last_y),
    }
}

#[expect(clippy::inline_always)]
#[inline(always)]
pub(super) fn unscaled_area_bounds(
    [x16, y16]: [i32; 2],
    [width, height]: [usize; 2],
    candidate: MotionVector,
    [sub_x, sub_y]: [u32; 2],
    scaling: &PlaneScaling,
) -> ReferenceAreaBounds {
    let padding = |size: usize| if size == 4 { (1, 2) } else { (3, 4) };
    let (x_padding, y_padding) = (padding(width), padding(height));
    let x = (x16 + ((2 * candidate.col) >> sub_x)) >> 4;
    let y = (y16 + ((2 * candidate.row) >> sub_y)) >> 4;
    let clamp = |value: i32, last: i32| value.max(0).min(last);
    ReferenceAreaBounds {
        first_x: clamp(x - x_padding.0, scaling.last_x),
        first_y: clamp(y - y_padding.0, scaling.last_y),
        last_x: clamp(x + width as i32 - 1 + x_padding.1, scaling.last_x),
        last_y: clamp(y + height as i32 - 1 + y_padding.1, scaling.last_y),
    }
}

pub(super) fn bilinear_search_window<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    view: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
    output: &mut [u16],
) -> bool {
    let window = match params.w {
        16 => search_window::<T, 16, 2, 15>(backend, view, params, output),
        24 => search_window::<T, 24, 3, 23>(backend, view, params, output),
        _ => false,
    };
    window
        || splot_recon::subpel_predict_bilinear_u8_with(backend, view, params, output, params.w)
        || (params.w == 8 && unclamped_8x8(backend, view, params, output))
}

#[inline(never)]
fn unclamped_8x8<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    view: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
    output: &mut [u16],
) -> bool {
    let (x0, y0) = (params.start_x >> 10, params.start_y >> 10);
    if params.interp != InterpolationFilter::Bilinear
        || (params.step_x, params.step_y, params.h) != (1 << 10, 1 << 10, 8)
        || x0 < params.first_x.max(0)
        || y0 < params.first_y.max(0)
        || x0 + 8 > params.last_x
        || y0 + 8 > params.last_y
    {
        return false;
    }
    let (Some(output), Some(spans)) = (
        output.first_chunk_mut::<64>(),
        view.readable_spans::<9>(
            core::array::from_fn(|row| y0 as usize + row),
            x0 as usize,
            9,
        ),
    ) else {
        return false;
    };
    let (spans, pad) = (spans.map(<[T]>::first_chunk::<9>), [T::default(); 9]);
    if spans.iter().any(Option::is_none) {
        return false;
    }
    let spans = spans.map(|span| span.unwrap_or(&pad));
    let h = ((params.start_x >> 6) & 15) as u16;
    let v = ((params.start_y >> 6) & 15) as u16;
    let max_sample = params.bit_depth.max_sample();
    splot_core::with_simd!(backend, simd => {
        let horizontal = |span: &[T; 9]| {
            let lanes = |at: usize| sample_lanes(simd, span, at);
            lanes(0) * (16 - h) + lanes(1) * h
        };
        let mut top = horizontal(spans[0]);
        for (row, span) in spans.iter().skip(1).enumerate() {
            let bottom = horizontal(span);
            if let Some(slot) = output.get_mut(row * 8..).and_then(<[u16]>::first_chunk_mut::<8>) {
                vertical_blend::<_, T>(simd, top, bottom, v, max_sample).store_array(slot);
            }
            top = bottom;
        }
    });
    true
}

#[inline(never)]
fn search_window<T: ReconSample, const N: usize, const G: usize, const M: usize>(
    backend: splot_core::simd::SimdBackend,
    view: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
    output: &mut [u16],
) -> bool {
    let (x0, y0) = (params.start_x >> 10, params.start_y >> 10);
    if params.interp != InterpolationFilter::Bilinear
        || (params.step_x, params.step_y, params.w, params.h) != (1 << 10, 1 << 10, N, N)
        || [params.first_x, params.last_x, params.first_y, params.last_y]
            != [x0 + 1, x0 + M as i32, y0 + 1, y0 + M as i32]
        || x0 + 1 < 0
        || y0 + 1 < 0
    {
        return false;
    }
    let (Some(output), Some(spans)) = (
        output.get_mut(..N * N),
        view.readable_spans::<M>(
            core::array::from_fn(|row| (y0 + 1) as usize + row),
            (x0 + 1) as usize,
            M,
        ),
    ) else {
        return false;
    };
    let h = ((params.start_x >> 6) & 15) as u16;
    let v = ((params.start_y >> 6) & 15) as u16;
    let max_sample = params.bit_depth.max_sample();
    splot_core::with_simd!(backend, simd => {
        let horizontal = |span: &[T; M]| -> [u16x8<_>; G] {
            core::array::from_fn(|g| {
                let (left, right) = if g == 0 {
                    let s = sample_lanes(simd, span, 0);
                    (u16x8::splat(simd, s[0]).slide::<7>(s), s)
                } else if g + 1 == G {
                    let s = sample_lanes(simd, span, 8 * g - 1);
                    (s, s.slide::<1>(u16x8::splat(simd, s[7])))
                } else {
                    (sample_lanes(simd, span, 8 * g - 1), sample_lanes(simd, span, 8 * g))
                };
                left * (16 - h) + right * h
            })
        };
        let mut upper = None;
        for row in 0..N {
            let lower = if let Some(span) = spans.get(row) {
                let Some(span) = span.first_chunk::<M>() else {
                    return false;
                };
                horizontal(span)
            } else {
                let Some(upper) = upper else {
                    return false;
                };
                upper
            };
            let top = upper.unwrap_or(lower);
            for g in 0..G {
                if let Some(slot) = output
                    .get_mut(row * N + 8 * g..)
                    .and_then(<[u16]>::first_chunk_mut::<8>)
                {
                    vertical_blend::<_, T>(simd, top[g], lower[g], v, max_sample).store_array(slot);
                }
            }
            upper = Some(lower);
        }
        true
    })
}

#[inline]
fn sample_lanes<S: Simd, T: ReconSample>(simd: S, span: &[T], at: usize) -> u16x8<S> {
    if let Some(samples) = T::u16_slice(span).and_then(|span| span.get(at..)?.first_chunk::<8>()) {
        return u16x8::load_array_ref(simd, samples);
    }
    if let Some(samples) = T::u8_slice(span).and_then(|span| span.get(at..)?.first_chunk::<8>()) {
        let bytes = u64x2::load_array(simd, [u64::from_le_bytes(*samples), 0]);
        return bytes.bitcast::<u8x16<S>>().widen().0;
    }
    u16x8::splat(simd, 0)
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn vertical_blend<S: Simd, T: ReconSample>(
    simd: S,
    top: u16x8<S>,
    bottom: u16x8<S>,
    v: u16,
    max: u16,
) -> u16x8<S> {
    splot_recon::bilinear_blend_rows::<S, T>(top, bottom, v).min(u16x8::splat(simd, max))
}

pub(super) type SearchBytes = [[u8; SEARCH_AREA]; 2];
pub(super) type SearchSamples = [[u16; SEARCH_AREA]; 2];
pub(super) const SEARCH_AREA: usize = (REFINEMV_UNIT_SIZE + 8) * (REFINEMV_UNIT_SIZE + 8);

pub(super) fn search_unit<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    luma: &[LumaReference<'_, T>; 2],
    (at, size): ([i32; 2], [usize; 2]),
    (candidates, allow_center): ([MotionVector; 2], bool),
    bytes: &mut SearchBytes,
    samples: &mut SearchSamples,
) -> Result<([MotionVector; 2], bool)> {
    if !search_range_allowed(candidates) {
        return Ok((candidates, false));
    }
    let area = (at, size.map(|extent| extent + 8));
    let (dx, dy) = if T::u8_slice(&[]).is_some() {
        if allow_center
            && fullpel_center_ends_search(backend, luma, area, candidates)? == Some(true)
        {
            return Ok((candidates, false));
        }
        search_windows(
            backend,
            luma,
            area,
            candidates,
            allow_center,
            bytes.each_mut(),
        )?
    } else {
        search_windows(
            backend,
            luma,
            area,
            candidates,
            allow_center,
            samples.each_mut(),
        )?
    };
    Ok((refined_mvs(candidates, dx, dy), true))
}

fn refined_mvs(candidates: [MotionVector; 2], dx: i32, dy: i32) -> [MotionVector; 2] {
    [
        MotionVector {
            row: candidates[0].row + dy * 8,
            col: candidates[0].col + dx * 8,
        },
        MotionVector {
            row: candidates[1].row - dy * 8,
            col: candidates[1].col - dx * 8,
        },
    ]
}

pub(super) struct TipFullpelViews<'a, T: ReconSample> {
    views: [&'a PlaneSlice<'a, T>; 2],
    last: [(i32, i32); 2],
    shift: u32,
    max_sample: u16,
}

pub(super) fn fullpel_candidates(mvs: [MotionVector; 2]) -> bool {
    mvs.iter().all(|mv| (mv.row | mv.col).trailing_zeros() >= 3)
}

impl<'a, T: ReconSample> TipFullpelViews<'a, T> {
    pub(super) fn new(
        sink: &CurrentFrameSurface<'_, '_, T>,
        batch: &CompoundMcBlock<'a, T>,
        ([_, y], mvs): ([i32; 2], [MotionVector; 2]),
        offset: ByteOffset,
    ) -> Option<Self> {
        let frame_size = sink.info().coded_luma_size();
        let references = batch.references;
        if references
            .iter()
            .any(|reference| reference.info().coded_luma_size() != frame_size)
        {
            return None;
        }
        let reach = if batch.search_refinemv && search_range_allowed(mvs) {
            8
        } else {
            7
        };
        let view = |reference: usize| {
            let last_row = y + (mvs[reference].row >> 3) + reach;
            references[reference]
                .plane_view(PlaneId::Y, last_row, offset)
                .ok()
        };
        let views = [view(0)?, view(1)?];
        let last = core::array::from_fn(|reference| {
            let scaling = references[reference].scaling(PlaneId::Y);
            (
                scaling.last_x.min(views[reference].width() as i32 - 1),
                scaling.last_y,
            )
        });
        let bit_depth = sink.info().bit_depth();
        Some(Self {
            views,
            last,
            shift: u32::from(bit_depth.bits().saturating_sub(8)),
            max_sample: bit_depth.max_sample(),
        })
    }

    pub(super) fn motion_cell(
        &self,
        backend: splot_core::simd::SimdBackend,
        sink: &CurrentFrameSurface<'_, '_, T>,
        batch: &CompoundMcBlock<'_, T>,
        ([at_x, at_y], mvs): ([i32; 2], [MotionVector; 2]),
    ) -> Option<MotionCell> {
        let distances = batch.optflow_distances?;
        if !fullpel_candidates(mvs) {
            return None;
        }
        let searched = batch.search_refinemv && search_range_allowed(mvs);
        let (min_x, max_pad) = if searched { (2, 9) } else { (0, 7) };
        let orig = mvs.map(|mv| (at_x + (mv.col >> 3), at_y + (mv.row >> 3)));
        let mut xs = [0usize; 2];
        let mut rows = [[0usize; 8]; 2];
        for (reference, (x, y)) in orig.into_iter().enumerate() {
            let (last_x, last_y) = self.last[reference];
            if x < min_x || x + max_pad > last_x {
                return None;
            }
            xs[reference] = x as usize;
            rows[reference] = core::array::from_fn(|k| (y + k as i32).clamp(0, last_y) as usize);
        }
        if searched {
            let center_rows = core::array::from_fn(|r| {
                let (y, last_y) = (orig[r].1, self.last[r].1);
                core::array::from_fn(|k| (y + 2 * k as i32 - 2).clamp(0, last_y) as usize)
            });
            let spans = self.spans(xs.map(|x| x - 2), center_rows, 12)?;
            let center = center_sad(backend, &spans, self.max_sample) >> self.shift;
            if center - (center >> 3) >= 12 * 12 * 2 {
                return None;
            }
        }
        self.optflow_cell(backend, sink, batch, xs, rows, mvs, distances)
    }

    #[expect(clippy::too_many_arguments)]
    fn optflow_cell(
        &self,
        backend: splot_core::simd::SimdBackend,
        sink: &CurrentFrameSurface<'_, '_, T>,
        batch: &CompoundMcBlock<'_, T>,
        xs: [usize; 2],
        rows: [[usize; 8]; 2],
        mvs: [MotionVector; 2],
        distances: [i32; 2],
    ) -> Option<MotionCell> {
        let spans = self.spans(xs, rows, 8)?;
        let rows = spans.map(|spans| {
            let mut rows = [0u64; 8];
            for (row, span) in rows.iter_mut().zip(spans) {
                *row = u64::from_le_bytes(*T::u8_slice(span)?.first_chunk::<8>()?);
            }
            Some(rows)
        });
        let threshold = batch.optflow_sad_threshold;
        let delta = if let [Some(first), Some(second)] = rows {
            splot_recon::optflow_unit_8x8_u8_with(backend, [first, second], distances, threshold)
        } else {
            let rows = spans.map(|spans| {
                let mut rows = [[0u16; 8]; 8];
                for (row, span) in rows.iter_mut().zip(spans) {
                    *row = *T::u16_slice(span)?.first_chunk::<8>()?;
                }
                Some(rows)
            });
            let [first, second] = rows;
            splot_recon::optflow_unit_8x8_u16_with(
                backend,
                [first?, second?],
                sink.info().bit_depth(),
                distances,
                threshold,
            )
        };
        Some(MotionCell::refined(mvs, delta))
    }

    fn spans<const N: usize>(
        &self,
        xs: [usize; 2],
        rows: [[usize; N]; 2],
        width: usize,
    ) -> Option<[[&[T]; N]; 2]> {
        let [first, second] = [0, 1].map(|reference| {
            self.views[reference].readable_spans(rows[reference], xs[reference], width)
        });
        Some([first?, second?])
    }
}

#[inline]
fn center_sad<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    [left, right]: &[[&[T]; 6]; 2],
    max: u16,
) -> u32 {
    const HIGH_HALF: [u16; 8] = [0, 0, 0, 0, u16::MAX, u16::MAX, u16::MAX, u16::MAX];
    splot_core::with_simd!(backend, simd => {
        let max = u16x8::splat(simd, max);
        let mut sums = [u16x8::splat(simd, 0); 2];
        for (left, right) in left.iter().zip(right) {
            for (sum, at) in sums.iter_mut().zip([0, 4]) {
                let [left, right] = [left, right].map(|row| sample_lanes(simd, row, at).min(max));
                *sum += left.max(right) - left.min(right);
            }
        }
        let [low, high] = sums;
        let (even, odd) = (low + (high & u16x8::load_array_ref(simd, &HIGH_HALF))).widen();
        (even + odd).reduce_sum()
    })
}

pub(super) fn tip_refinemv_optflow_motion_cell<'a, T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    block: &CompoundMcBlock<'_, T>,
    (at, candidates): ([i32; 2], [MotionVector; 2]),
    search: &mut TipSearchScratch,
    luma: &[LumaReference<'a, T>; 2],
    carries: &mut [splot_recon::BilinearOverlapCarry<'a, T>; 2],
) -> Result<Option<MotionCell>> {
    let Some(distances) = block.optflow_distances else {
        return Ok(None);
    };
    if !block.search_refinemv || !search_range_allowed(candidates) {
        return Ok(None);
    }
    let TipSearchScratch {
        predictions,
        windows,
    } = search;
    let threshold = block.optflow_sad_threshold;
    let area = (at, [TIP_PREDICTION_SIZE; 2]);
    let (base_mvs, delta) = if T::u8_slice(&[]).is_some() {
        let (dx, dy) = search_windows(backend, luma, area, candidates, true, windows.each_mut())?;
        let rows = unit_rows(windows, dx, dy).map(|rows| rows.map(u64::from_le_bytes));
        (
            refined_mvs(candidates, dx, dy),
            splot_recon::optflow_unit_8x8_u8_with(backend, rows, distances, threshold),
        )
    } else {
        let (dx, dy) = tip_search(backend, luma, area, candidates, predictions, carries)?;
        let (rows, bit_depth) = (unit_rows(predictions, dx, dy), luma[0].bit_depth());
        (
            refined_mvs(candidates, dx, dy),
            splot_recon::optflow_unit_8x8_u16_with(backend, rows, bit_depth, distances, threshold),
        )
    };
    Ok(Some(MotionCell::refined(base_mvs, delta)))
}

#[inline]
fn unit_rows<S: Copy + Default>(
    windows: &[[S; SEARCH_AREA]; 2],
    dx: i32,
    dy: i32,
) -> [[[S; 8]; 8]; 2] {
    let starts = [unit_start(dx, dy), unit_start(-dx, -dy)];
    [0, 1].map(|reference| {
        let unit = windows[reference]
            .get(starts[reference]..)
            .and_then(<[S]>::first_chunk::<{ 7 * TIP_PREDICTION_SIZE + 8 }>);
        core::array::from_fn(|row| {
            unit.and_then(|unit| unit.get(row * TIP_PREDICTION_SIZE..)?.first_chunk::<8>())
                .copied()
                .unwrap_or_default()
        })
    })
}

const fn unit_start(dx: i32, dy: i32) -> usize {
    ((4 + dy) * TIP_PREDICTION_SIZE as i32 + 4 + dx) as usize
}

fn tip_search<'a, T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    luma: &[LumaReference<'a, T>; 2],
    area: ([i32; 2], [usize; 2]),
    candidates: [MotionVector; 2],
    [pred0, pred1]: &mut SearchSamples,
    carries: &mut [splot_recon::BilinearOverlapCarry<'a, T>; 2],
) -> Result<(i32, i32)> {
    let search_mv = |candidate: MotionVector| MotionVector {
        row: candidate.row - SEARCH_PADDING,
        col: candidate.col - SEARCH_PADDING,
    };
    for (((luma, carry), candidate), prediction) in
        luma.iter().zip(carries.iter_mut()).zip(candidates).zip([
            &mut pred0[..TIP_PREDICTION_AREA],
            &mut pred1[..TIP_PREDICTION_AREA],
        ])
    {
        initial_luma_prediction::<_, 2>(
            backend,
            luma,
            area,
            search_mv(candidate),
            Some((candidate, [8; 2])),
            Some(carry),
            prediction,
        )?;
    }
    let bit_depth = luma[0].bit_depth();
    let center = splot_core::with_simd!(backend, simd => tip_refinemv_sad(simd, pred0, pred1, 0, 0))
        >> bit_depth.bits().saturating_sub(8);
    let center_sad = center - (center >> 3);
    let (dx, dy) = if center_sad < 12 * 12 * 2 {
        (0, 0)
    } else {
        for ((luma, candidate), prediction) in luma.iter().zip(candidates).zip([
            &mut pred0[..TIP_PREDICTION_AREA],
            &mut pred1[..TIP_PREDICTION_AREA],
        ]) {
            initial_luma_prediction::<_, 0>(
                backend,
                luma,
                area,
                search_mv(candidate),
                Some((candidate, [8; 2])),
                None,
                prediction,
            )?;
        }
        splot_core::with_simd!(backend, simd => search_tip_refinemv_offset(simd, pred0, pred1, center_sad, bit_depth))
    };
    Ok((dx, dy))
}

fn search_tip_refinemv_offset<S: Simd, const N: usize>(
    simd: S,
    pred0: &[u16; N],
    pred1: &[u16; N],
    mut best_sad: u32,
    bit_depth: splot_recon::BitDepth,
) -> (i32, i32) {
    let mut best = (0, 0);
    for &(dy, dx) in &SEARCH_NEIGHBORS {
        let sad =
            tip_refinemv_sad(simd, pred0, pred1, dx, dy) >> bit_depth.bits().saturating_sub(8);
        if sad < best_sad {
            best_sad = sad;
            best = (dx, dy);
        }
    }
    best
}

#[inline]
fn tip_refinemv_sad<S: Simd, const N: usize>(
    simd: S,
    pred0: &[u16; N],
    pred1: &[u16; N],
    dx: i32,
    dy: i32,
) -> u32 {
    splot_core::in_scope!(simd, {
        const STEP: usize = 2 * TIP_PREDICTION_SIZE;
        const SPAN: usize = 5 * STEP + 16;
        const ACTIVE: [i16; 16] = [1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0];
        let start = {
            #[inline(always)]
            |dx: i32, dy: i32| ((2 + dy) * TIP_PREDICTION_SIZE as i32 + 2 + dx) as usize
        };
        let (Some(left), Some(right)) = (
            pred0
                .get(start(dx, dy)..)
                .and_then(<[u16]>::first_chunk::<SPAN>),
            pred1
                .get(start(-dx, -dy)..)
                .and_then(<[u16]>::first_chunk::<SPAN>),
        ) else {
            return u32::MAX;
        };
        let mut sum = i16x16::splat(simd, 0);
        for row in 0..6 {
            let at = row * STEP;
            if let (Some(a), Some(b)) = (left[at..].first_chunk(), right[at..].first_chunk()) {
                let a = u16x16::load_array_ref(simd, a);
                let b = u16x16::load_array_ref(simd, b);
                sum += (a - b).bitcast::<i16x16<S>>().abs();
            }
        }
        simd.pairwise_dot_product_i16x16(sum, i16x16::load_array_ref(simd, &ACTIVE))
            .reduce_sum() as u32
    })
}

#[inline]
fn search_range_allowed(candidates: [MotionVector; 2]) -> bool {
    candidates.into_iter().all(|mv| {
        [mv.row, mv.col].into_iter().all(|component| {
            (MV_LOW + 1 + SEARCH_PADDING..=MV_UPP - 1 - 2 * 8).contains(&component)
        })
    })
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn reference_area_uses_the_refinemv_extension() {
        let scaling = crate::prediction::inter::mv_scaling::derive_plane_scaling(
            16, 16, 0, 0, 0, 0, 64, 64, 64, 64,
        );
        assert_eq!(
            unscaled_area_bounds(
                [16 << 4, 16 << 4],
                [16, 16],
                MotionVector::ZERO,
                [0, 0],
                &scaling
            ),
            ReferenceAreaBounds {
                first_x: 13,
                first_y: 13,
                last_x: 35,
                last_y: 35,
            }
        );
    }
}

#[cfg(test)]
#[path = "tip_fullpel_tests.rs"]
mod tip_fullpel_tests;
