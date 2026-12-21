// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::optflow::{LumaReference, initial_luma_prediction, search_start, search_windows};
use super::*;
use crate::prediction::inter::mv_scaling::PlaneScaling;
use crate::prediction::inter::read_mv::{MV_LOW, MV_UPP};
use splot_recon::{OptflowSums, optflow_unit_8x8_with_kernels};

const REFINEMV_UNIT_SIZE: usize = 16;
pub(super) const TIP_PREDICTION_SIZE: usize = 16;

#[derive(Debug)]
#[repr(align(64))]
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

pub(super) type SearchBytes = [[u8; SEARCH_AREA]; 2];
pub(super) type SearchSamples = [[u16; SEARCH_AREA]; 2];
pub(super) const SEARCH_AREA: usize = (REFINEMV_UNIT_SIZE + 8) * (REFINEMV_UNIT_SIZE + 8);

pub(super) fn search_unit<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    kernels: splot_recon::KernelSelection,
    luma: &[LumaReference<'_, T>; 2],
    (at, size): ([i32; 2], [usize; 2]),
    (candidates, allow_center): ([MotionVector; 2], bool),
    bytes: &mut SearchBytes,
    samples: &mut SearchSamples,
) -> Result<([MotionVector; 2], bool)> {
    if !search_range_allowed(candidates) {
        return Ok((candidates, false));
    }
    if allow_center
        && let Some(areas) = fullpel_areas(luma, at, size, candidates, CENTRE_MARGIN)
        && centre_ends_search(backend, kernels, areas, size, luma[0].bit_depth())
    {
        return Ok((candidates, false));
    }
    let area = (at, size.map(|extent| extent + 8));
    let (dx, dy) = if T::u8_slice(&[]).is_some() {
        search_windows(
            backend,
            kernels,
            luma,
            area,
            candidates,
            allow_center,
            bytes.each_mut(),
        )?
    } else {
        let carries = [None, None];
        search_samples(
            backend,
            kernels,
            luma,
            area,
            candidates,
            allow_center,
            samples,
            carries,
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

pub(super) fn fullpel_candidates(mvs: [MotionVector; 2]) -> bool {
    mvs.iter().all(|mv| (mv.row | mv.col).trailing_zeros() >= 3)
}

/// The rows and columns around a unit that the centre of its search also covers.
pub(super) const CENTRE_MARGIN: usize = 2;

/// The samples of both references from `margin` rows and columns before the full-sample unit at `at` on and their strides, or `None` unless the frame holds the unit with that margin.
#[inline]
pub(super) fn fullpel_areas<'a, T: ReconSample>(
    luma: &[LumaReference<'a, T>; 2],
    at: [i32; 2],
    size: [usize; 2],
    candidates: [MotionVector; 2],
    margin: usize,
) -> Option<[(&'a [T], usize); 2]> {
    if !fullpel_candidates(candidates) {
        return None;
    }
    let area = |luma: &LumaReference<'a, T>, mv: MotionVector| {
        let start = [at[0] + (mv.col >> 3), at[1] + (mv.row >> 3)].map(|at| at - margin as i32);
        luma.search?
            .area(start, size.map(|extent| extent + 2 * margin))
    };
    Some([
        area(&luma[0], candidates[0])?,
        area(&luma[1], candidates[1])?,
    ])
}

/// Whether the § 7.13.3.6 search of a `size` unit ends at its centre, given the [`fullpel_areas`] of that centre.
#[inline]
pub(super) fn centre_ends_search<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    kernels: splot_recon::KernelSelection,
    areas: [(&[T], usize); 2],
    size: [usize; 2],
    bit_depth: splot_recon::BitDepth,
) -> bool {
    let [w, h] = size.map(|extent| extent + 2 * CENTRE_MARGIN);
    splot_recon::refinemv_area_sad_with_kernels(backend, kernels, areas, [w, h]).is_some_and(
        |sad| {
            let sad = sad >> bit_depth.bits().saturating_sub(8);
            sad - (sad >> 3) < (2 * w * h) as u32
        },
    )
}

/// The refined motion of an 8x8 TIP unit whose full-sample candidates the search keeps, or `None` when it has to run.
#[inline]
pub(super) fn tip_fullpel_motion_cell<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    kernels: splot_recon::KernelSelection,
    block: &CompoundMcBlock<'_, T>,
    (at, candidates): ([i32; 2], [MotionVector; 2]),
    luma: &[LumaReference<'_, T>; 2],
    lane: (&mut OptflowSums, usize),
) -> Option<([MotionVector; 2], bool)> {
    let size = fullpel_candidates(candidates).then_some([8; 2])?;
    let searched = block.search_refinemv && search_range_allowed(candidates);
    let margin = if searched { CENTRE_MARGIN } else { 0 };
    let (areas, bit_depth) = (
        fullpel_areas(luma, at, size, candidates, margin)?,
        luma[0].bit_depth(),
    );
    if searched && !centre_ends_search(backend, kernels, areas, size, bit_depth) {
        return None;
    }
    let units = areas.map(|(samples, stride)| {
        let unit = samples.get(margin * (stride + 1)..);
        (unit.unwrap_or_default(), stride)
    });
    let (distances, threshold) = (block.optflow_distances?, block.optflow_sad_threshold);
    let solve = optflow_unit_8x8_with_kernels(
        backend, kernels, units, bit_depth, distances, threshold, lane,
    );
    Some((candidates, solve))
}

#[expect(clippy::too_many_arguments)]
pub(super) fn tip_refinemv_optflow_motion_cell<'a, T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    kernels: splot_recon::KernelSelection,
    block: &CompoundMcBlock<'_, T>,
    (at, candidates): ([i32; 2], [MotionVector; 2]),
    search: &mut TipSearchScratch,
    luma: &[LumaReference<'a, T>; 2],
    carries: &mut [splot_recon::BilinearOverlapCarry<'a, T>; 2],
    lane: (&mut OptflowSums, usize),
) -> Result<Option<([MotionVector; 2], bool)>> {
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
    let (threshold, bit_depth) = (block.optflow_sad_threshold, luma[0].bit_depth());
    let area = (at, [TIP_PREDICTION_SIZE; 2]);
    let ((dx, dy), solve) = if T::u8_slice(&[]).is_some() {
        let moved = search_windows(
            backend,
            kernels,
            luma,
            area,
            candidates,
            true,
            windows.each_mut(),
        )?;
        let units = window_units(windows, moved);
        let solve = optflow_unit_8x8_with_kernels(
            backend, kernels, units, bit_depth, distances, threshold, lane,
        );
        (moved, solve)
    } else {
        let carries = carries.each_mut().map(Some);
        let moved = search_samples(
            backend,
            kernels,
            luma,
            area,
            candidates,
            true,
            predictions,
            carries,
        )?;
        let units = window_units(predictions, moved);
        let solve = optflow_unit_8x8_with_kernels(
            backend, kernels, units, bit_depth, distances, threshold, lane,
        );
        (moved, solve)
    };
    Ok(Some((refined_mvs(candidates, dx, dy), solve)))
}

#[inline]
fn window_units<S>(windows: &[[S; SEARCH_AREA]; 2], (dx, dy): (i32, i32)) -> [(&[S], usize); 2] {
    const SPAN: usize = 7 * TIP_PREDICTION_SIZE + 8;
    let [first, second] = windows;
    [(first, unit_start(dx, dy)), (second, unit_start(-dx, -dy))].map(|(window, start)| {
        let unit = window.get(start..).and_then(<[S]>::first_chunk::<SPAN>);
        (unit.map_or(&[][..], |unit| &unit[..]), TIP_PREDICTION_SIZE)
    })
}

const fn unit_start(dx: i32, dy: i32) -> usize {
    ((4 + dy) * TIP_PREDICTION_SIZE as i32 + 4 + dx) as usize
}

#[expect(clippy::inline_always, reason = "TIP units have one size")]
#[expect(clippy::too_many_arguments)]
#[inline(always)]
fn search_samples<'a, T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    kernels: splot_recon::KernelSelection,
    luma: &[LumaReference<'a, T>; 2],
    area @ (at, size): ([i32; 2], [usize; 2]),
    candidates: [MotionVector; 2],
    allow_center: bool,
    samples: &mut SearchSamples,
    carries: [Option<&mut splot_recon::BilinearOverlapCarry<'a, T>>; 2],
) -> Result<(i32, i32)> {
    if allow_center {
        let unit = size.map(|extent| extent.saturating_sub(8));
        for (r, (carry, samples)) in carries.into_iter().zip(samples.iter_mut()).enumerate() {
            let (candidate, luma) = (candidates[r], &luma[r]);
            if let (Some(carry), Some(plane)) = (carry, &luma.search)
                && refinemv_window_centre_with(
                    backend,
                    plane,
                    search_start(at, candidate),
                    samples,
                    carry,
                )
            {
                continue;
            }
            let start = MotionVector {
                row: candidate.row - SEARCH_PADDING,
                col: candidate.col - SEARCH_PADDING,
            };
            let bounds = Some((candidate, unit));
            initial_luma_prediction::<_, 2>(backend, kernels, luma, area, start, bounds, samples)?;
        }
    }
    search_windows(
        backend,
        kernels,
        luma,
        area,
        candidates,
        allow_center,
        samples.each_mut(),
    )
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
