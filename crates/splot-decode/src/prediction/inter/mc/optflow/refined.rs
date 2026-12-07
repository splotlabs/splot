// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! A compound block that is not TIP and refines its motion: the § 7.13.3.3
//! refine-MV units and the § 7.13.3.8 optical-flow cells of its luma, then
//! every plane predicted cell by cell straight into the frame, with U and V
//! sharing one pass of placements.

use super::super::refinemv::{SEARCH_AREA, search_unit};
use super::*;
use crate::DecodeHeaderStateError;

/// The cells of one refined block and the scratch that derives and predicts
/// them, kept by the caller so that no block allocates or zeroes them.
#[derive(Debug)]
pub struct RefinedUnits {
    cells: Vec<MotionCell>,
    columns: usize,
    /// The luma size cells are indexed by: the optical-flow cell, or 16 for
    /// the refine-MV units of a block without optical flow.
    unit_size: usize,
    fullpel_runs: bool,
    optflow: OptflowScratch,
    initial: [Vec<u16>; 2],
    bytes: [[u8; SEARCH_AREA]; 2],
    samples: [[u16; SEARCH_AREA]; 2],
    program: Option<Box<GridProgram>>,
}

impl Default for RefinedUnits {
    fn default() -> Self {
        Self {
            cells: Vec::new(),
            columns: 0,
            unit_size: 0,
            fullpel_runs: false,
            optflow: OptflowScratch::default(),
            initial: [Vec::new(), Vec::new()],
            bytes: [[0; SEARCH_AREA]; 2],
            samples: [[0; SEARCH_AREA]; 2],
            program: None,
        }
    }
}

impl RefinedUnits {
    /// The § 7.22 motion vectors of the 8x8 luma unit at offset `(x, y)`:
    /// the stored vectors of its cell, or for 4x4 cells the base vectors
    /// moved by the rounded mean of the four deltas, a cell outside the
    /// block counting as a zero delta.
    pub(crate) fn temporal_mvs_at_luma_offset(
        &self,
        x: usize,
        y: usize,
    ) -> splot_recon::Result<[MotionVector; 2]> {
        let cell = |x: usize, y: usize| {
            let column = x / self.unit_size.max(1);
            (column < self.columns)
                .then(|| {
                    self.cells
                        .get(y / self.unit_size.max(1) * self.columns + column)
                })
                .flatten()
                .copied()
        };
        let lookup = ReconError::ArithmeticOverflow {
            context: "refined motion lookup",
        };
        let first = cell(x, y).ok_or(lookup)?;
        if self.unit_size != 4 {
            return Ok(stored_mvs(first));
        }
        let mut delta_sum = [[0i32; 2]; 2];
        for (dx, dy) in [(0, 0), (4, 0), (0, 4), (4, 4)] {
            let Some(cell) = cell(x + dx, y + dy) else {
                continue;
            };
            for (reference, sum) in delta_sum.iter_mut().enumerate() {
                sum[0] += cell.mvs[reference][0] - cell.base_mvs[reference].row * 2;
                sum[1] += cell.mvs[reference][1] - cell.base_mvs[reference].col * 2;
            }
        }
        Ok(core::array::from_fn(|reference| MotionVector {
            row: first.base_mvs[reference].row + round2_signed_i32(delta_sum[reference][0], 3),
            col: first.base_mvs[reference].col + round2_signed_i32(delta_sum[reference][1], 3),
        }))
    }

    #[cfg(test)]
    pub(crate) fn cell_mvs(&self, index: usize) -> Option<[[i32; 2]; 2]> {
        self.cells.get(index).map(|cell| cell.mvs)
    }

    #[cfg(test)]
    pub(in crate::prediction::inter::mc) fn with_cells(
        cells: Vec<MotionCell>,
        columns: usize,
        unit_size: usize,
        fullpel_runs: bool,
    ) -> Self {
        Self {
            cells,
            columns,
            unit_size,
            fullpel_runs,
            ..Self::default()
        }
    }
}

/// Derives the luma motion of the refined compound `block` into `units`:
/// per § 7.13.3.3 refine-MV unit (16x16 at most) its § 7.13.3.6 search and,
/// with optical flow, the § 7.13.3.9 delta of each 8x8 cell, from the
/// unit's bilinear search area when the search built it; with optical flow
/// alone, the delta of each cell of the whole block (§ 7.13.3.8: 4x4 cells
/// in an 8x8 block, else 8x8). Optical flow and refine-MV need unscaled
/// references (§ 5.20.7.6 `opfl_allowed_for_refs`, § 5.20.7.17
/// `is_refinemv_allowed_reference`), so a scaled one is a state error.
pub(crate) fn refine_block_units<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    sink: &CurrentFrameSurface<'_, '_, T>,
    block: &CompoundMcBlock<'_, T>,
    units: &mut RefinedUnits,
    offset: ByteOffset,
) -> Result<()> {
    let (width, height) = (block.rect.luma_w, block.rect.luma_h);
    let candidates = [block.mv0, block.mv1];
    let bit_depth = sink.info().bit_depth();
    let mut luma = LumaReference::pair(sink.info(), block, offset);
    if luma.iter().any(|luma| luma.scaling.is_scaled()) || width == 0 || height == 0 {
        return Err(DecodeHeaderStateError::InvalidInterBlockModeState.into());
    }
    let RefinedUnits {
        cells,
        columns,
        unit_size,
        fullpel_runs,
        optflow,
        initial,
        bytes,
        samples,
        ..
    } = units;
    let [first, second] = initial;
    if !block.use_refinemv {
        let Some(distances) = block.optflow_distances else {
            return Err(DecodeHeaderStateError::InvalidInterBlockModeState.into());
        };
        let size = super::optflow_unit_size(width, height);
        let len = width * height;
        let [pred0, pred1] = [first, second].map(|buffer| super::super::grown(buffer, len));
        for ((luma, mv), prediction) in luma
            .iter_mut()
            .zip(candidates)
            .zip([&mut *pred0, &mut *pred1])
        {
            initial_luma_prediction::<_, 0>(
                backend,
                luma,
                block.rect,
                mv,
                InterpolationFilter::Bilinear,
                None,
                None,
                prediction,
            )?;
        }
        let deltas = derive_optflow_mv_deltas_into_with(
            backend,
            [&*pred0, &*pred1],
            [0; 2],
            width,
            [width, height],
            size,
            bit_depth,
            distances,
            optflow,
        )?;
        cells.clear();
        cells.extend(
            deltas
                .iter()
                .map(|&delta| MotionCell::from_optflow(candidates, delta)),
        );
        (*columns, *unit_size) = (width / size, size);
        *fullpel_runs = fullpel_run_pairs(cells, *columns);
        return Ok(());
    }
    let (unit_w, unit_h) = (width.min(16), height.min(16));
    let (cell_w, cell_h) = match block.optflow_distances {
        Some(_) => (8, 8),
        None => (unit_w, unit_h),
    };
    (*columns, *unit_size) = (
        width / cell_w,
        if cell_w == 8 && cell_h == 8 { 8 } else { 16 },
    );
    cells.clear();
    cells.resize(
        *columns * (height / cell_h),
        MotionCell::from_refinemv(candidates),
    );
    let len = unit_w * unit_h;
    let [pred0, pred1] = [first, second].map(|buffer| super::super::grown(buffer, len));
    let allow_center = !block.refinemv_switchable;
    for y in (0..height).step_by(unit_h) {
        for x in (0..width).step_by(unit_w) {
            let rect = McBlockRect::from_luma_rect(
                block.rect.luma_x + x,
                block.rect.luma_y + y,
                unit_w,
                unit_h,
            );
            let (mvs, searched) = if block.search_refinemv {
                search_unit(
                    backend,
                    &mut luma,
                    (rect, candidates, allow_center),
                    bytes,
                    samples,
                )?
            } else {
                (candidates, false)
            };
            let Some(distances) = block.optflow_distances else {
                if let Some(cell) = cells.get_mut(y / unit_h * *columns + x / unit_w) {
                    *cell = MotionCell::from_refinemv(mvs);
                }
                continue;
            };
            let stride = unit_w + 8;
            let offsets = [
                (mvs[0].col - candidates[0].col) / 8,
                (mvs[0].row - candidates[0].row) / 8,
            ];
            let starts = [1, -1].map(|sign| {
                (4 + sign * offsets[1]) as usize * stride + (4 + sign * offsets[0]) as usize
            });
            let size = [unit_w, unit_h];
            let deltas = if !searched {
                for (reference, prediction) in [&mut *pred0, &mut *pred1].into_iter().enumerate() {
                    initial_luma_prediction::<_, 0>(
                        backend,
                        &mut luma[reference],
                        rect,
                        mvs[reference],
                        InterpolationFilter::Bilinear,
                        Some((candidates[reference], unit_w, unit_h)),
                        None,
                        prediction,
                    )?;
                }
                derive_optflow_mv_deltas_into_with(
                    backend,
                    [&*pred0, &*pred1],
                    [0; 2],
                    unit_w,
                    size,
                    8,
                    bit_depth,
                    distances,
                    optflow,
                )?
            } else if T::u8_slice(&[]).is_some() {
                derive_optflow_mv_deltas_into_with(
                    backend,
                    bytes.each_ref().map(|a| &a[..]),
                    starts,
                    stride,
                    size,
                    8,
                    bit_depth,
                    distances,
                    optflow,
                )?
            } else {
                derive_optflow_mv_deltas_into_with(
                    backend,
                    samples.each_ref().map(|a| &a[..]),
                    starts,
                    stride,
                    size,
                    8,
                    bit_depth,
                    distances,
                    optflow,
                )?
            };
            let unit_columns = unit_w / 8;
            for (index, &delta) in deltas.iter().enumerate() {
                let at = (y / 8 + index / unit_columns) * *columns + x / 8 + index % unit_columns;
                if let Some(cell) = cells.get_mut(at) {
                    *cell = MotionCell::from_optflow(mvs, delta);
                }
            }
        }
    }
    *fullpel_runs = fullpel_run_pairs(cells, *columns);
    Ok(())
}

/// Predicts luma and both chroma planes of the refined `block` from the cells
/// [`refine_block_units`] derived.
pub(crate) fn predict_refined_block<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    sink: &mut CurrentFrameSurface<'_, '_, T>,
    block: &CompoundMcBlock<'_, T>,
    units: &mut RefinedUnits,
    offset: ByteOffset,
) -> Result<()> {
    let CompoundBlend::Average {
        implicit_mask,
        cwp_weight,
    } = block.blend
    else {
        return Err(DecodeHeaderStateError::InvalidInterBlockModeState.into());
    };
    if block.warp_params.iter().any(Option::is_some) {
        return Err(DecodeHeaderStateError::InvalidInterBlockModeState.into());
    }
    let info = sink.info();
    let program = units.program.get_or_insert_default();
    let pass = MotionGridPass {
        backend,
        info,
        block,
        cells: &units.cells,
        candidates: &[],
        columns: units.columns,
        fullpel_runs: units.fullpel_runs,
        check_uniform: implicit_mask && cwp_weight == CWP_EQUAL,
        cwp_weight,
        offset,
    };
    let (unit_w, unit_h) = (block.rect.luma_w.min(16), block.rect.luma_h.min(16));
    let refine_only = block.optflow_distances.is_none();
    let luma_cell = if refine_only {
        (unit_w, unit_h)
    } else {
        (units.unit_size, units.unit_size)
    };
    let [_, (_, sub_x, sub_y), _] = super::super::mc_planes(info.pixel_format());
    let chroma_cell = block.has_chroma.then(|| {
        if refine_only {
            (unit_w >> sub_x, unit_h >> sub_y)
        } else {
            (
                (units.unit_size >> sub_x).max(4),
                (units.unit_size >> sub_y).max(4),
            )
        }
    });
    pass.run_planes::<true, false>(sink, luma_cell, chroma_cell, program)
}

#[cfg(test)]
mod tests {

    use super::*;

    fn units(columns: usize, cells: Vec<MotionCell>) -> RefinedUnits {
        RefinedUnits {
            cells,
            columns,
            unit_size: 4,
            ..RefinedUnits::default()
        }
    }

    #[test]
    fn temporal_mvs_average_four_by_four_optflow_deltas_over_eight_by_eight() {
        let cell = |mvs| MotionCell {
            base_mvs: [MotionVector::ZERO; 2],
            mvs,
        };
        let units = units(
            2,
            vec![
                cell([[1, -1], [4, -4]]),
                cell([[2, -2], [4, -4]]),
                cell([[3, -3], [4, -4]]),
                cell([[4, -4], [4, -4]]),
            ],
        );
        assert_eq!(
            units.temporal_mvs_at_luma_offset(0, 0).unwrap(),
            [
                MotionVector { row: 1, col: -1 },
                MotionVector { row: 2, col: -2 }
            ]
        );
    }

    #[test]
    fn temporal_mvs_treat_cropped_four_by_four_units_as_zero_delta() {
        let cell = MotionCell {
            base_mvs: [MotionVector::ZERO; 2],
            mvs: [[4, -4], [0, 0]],
        };
        assert_eq!(
            units(1, vec![cell; 2])
                .temporal_mvs_at_luma_offset(0, 0)
                .unwrap(),
            [MotionVector { row: 1, col: -1 }, MotionVector::ZERO]
        );
    }
}
