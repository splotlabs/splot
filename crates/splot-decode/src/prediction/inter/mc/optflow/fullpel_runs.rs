// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Full-pel compound cells of a motion grid predicted together as row runs or whole grids.

use super::*;

mc_structs! {
    #[derive(Clone, Copy)]
    struct ClipArea { size: [usize; 2], centre: [MotionVector; 2], shrinks: bool }
}

mc_fns! {
    #[expect(clippy::too_many_arguments)]
    #[inline(never)]
    pub(super) fn predict_fullpel_runs[T: ReconSample](
        backend: SimdBackend, kernels: splot_recon::KernelSelection, prediction: &CompoundSubpelPlane<'_, T>, cells: &[MotionCell],
        refine: (&[[MotionVector; 2]], usize, usize), row_index: usize,
        [row, subblock_w, height]: [usize; 3], (sub_x, sub_y): (u32, u32),
        (bit_depth, interp, subblock_area): (splot_recon::BitDepth, InterpolationFilter, Option<(usize, usize)>),
        (implicit_mask, cwp_weight, frame): (bool, i16, (usize, usize)),
        output: &mut [T], output_stride: usize, mut second: Option<GridPlane<'_, '_, T>>,
    ) -> Result<[u64; 2]> => {
        let columns = (prediction.block_w / subblock_w).min(64);
        let row_cells = cells.get(row_index..row_index + columns).unwrap_or_default();
        let cand = |col: usize| refine.0.get((row_index + col) * refine.1);
        let (mut merged, mut start) = ([0u64; 2], 0);
        while start + 1 < row_cells.len() {
            let (cell, mut run) = (row_cells[start], 1);
            if row_cells[start + 1] == cell && fullpel_motion(cell.mvs, sub_x, sub_y) {
                while start + run < row_cells.len() && (run + 1) * subblock_w <= 64
                    && row_cells[start + run] == cell && cand(start + run) == cand(start)
                {
                    run += 1;
                }
            }
            let col = start * subblock_w;
            if run > 1
                && let Some(params) = fullpel_rect_params(
                    prediction, cell, cell_clip_area(refine, cell, row_index + start, subblock_area, (sub_x, sub_y)),
                    [col, row, run * subblock_w, height], (sub_x, sub_y), (bit_depth, interp), (implicit_mask, cwp_weight, frame),
                )
            {
                let run_cells = ((1 << run) - 1) << start;
                let run_plane = |[first, second]: [&PlaneSlice<'_, T>; 2], out: &mut [T], stride: usize| {
                    splot_recon::subpel_predict_block_compound_average_fast_validated_strided_into_with_kernels(
                        backend, kernels, first, &params[0], second, &params[1], cwp_weight, out, stride,
                    )
                };
                if run_plane(prediction.views, &mut output[col..], output_stride)? { merged[0] |= run_cells; }
                if let Some((views, out, stride)) = &mut second && run_plane(*views, &mut out[col..], *stride)? {
                    merged[1] |= run_cells;
                }
            }
            start += run;
        }
        Ok(merged)
    };

    fn cell_clip_area((candidates, step, unit_size): (&[[MotionVector; 2]], usize, usize), cell: MotionCell, cell_index: usize, subblock_area: Option<(usize, usize)>, (sx, sy): (u32, u32)) -> Option<ClipArea> => match candidates.get(cell_index * step) {
        Some(&centre) => Some(ClipArea { size: [unit_size >> sx, unit_size >> sy], centre, shrinks: true }),
        None => subblock_area.map(|(w, h)| ClipArea { size: [w, h], centre: cell.base_mvs, shrinks: false }),
    };

    fn fullpel_rect_params[T: ReconSample](
        prediction: &CompoundSubpelPlane<'_, T>, cell: MotionCell, area: Option<ClipArea>,
        [col, row, width, height]: [usize; 4], (sx, sy): (u32, u32),
        (bit_depth, interp): (splot_recon::BitDepth, InterpolationFilter),
        (implicit_mask, cwp_weight, frame): (bool, i16, (usize, usize)),
    ) -> Option<[SubpelPredictParams; 2]> => {
        if !fullpel_motion(cell.mvs, sx, sy) { return None; }
        let origin = [(prediction.plane_x + col) as i32, (prediction.plane_y + row) as i32];
        let scalings: [PlaneScaling; 2] = core::array::from_fn(|r| {
            prediction.scalings[r].with_prescaled_mv(origin[0], origin[1], cell.mvs[r][0], cell.mvs[r][1], sx, sy)
        });
        if !super::compound_average_weights_are_uniform(implicit_mask, cwp_weight, width, height, prediction.scalings, scalings, frame) {
            return None;
        }
        let (block, rect, extent) = ([prediction.block_w, prediction.block_h], [col, row], [width, height]);
        let params = |r: usize| -> Option<SubpelPredictParams> {
            let (plane, view) = (&prediction.scalings[r], prediction.views[r]);
            let start = [scalings[r].start_x, scalings[r].start_y];
            let mut bounds = [0, 0, plane.last_x, plane.last_y];
            if let Some(area) = area {
                let offsets = [0, 1].map(|a| rect[a] % area.size[a]);
                let size = [0, 1].map(|a| if area.shrinks { area.size[a].min(block[a] - (rect[a] - offsets[a])) } else { area.size[a] });
                let ab = super::refinemv::unscaled_area_bounds([0, 1].map(|a| (origin[a] - offsets[a] as i32) << 4), size, area.centre[r], [sx, sy], plane);
                let ab = [ab.first_x, ab.first_y, ab.last_x, ab.last_y];
                let last = [plane.last_x.min(view.width() as i32 - 1), plane.last_y.min(view.height() as i32 - 1)];
                for a in 0..2 {
                    let (off, ext) = (offsets[a], extent[a]);
                    let (first, end) = ((start[a] >> 10) - off as i32, (start[a] >> 10) + ext as i32 - 1);
                    let touched = (off + ext).div_ceil(area.size[a]) * area.size[a];
                    if off + ext <= size[a] {
                        (bounds[a], bounds[a + 2]) = (ab[a], ab[a + 2]);
                    } else if size[a] != area.size[a] || area.shrinks && rect[a] - off + touched > block[a]
                        || first < ab[a] || first + size[a] as i32 - 1 > ab[a + 2]
                        || end > last[a] || a == 1 && view.readable_row(end as usize).is_none()
                    {
                        return None;
                    }
                }
            }
            Some(SubpelPredictParams {
                interp, w: width, h: height, start_x: start[0], start_y: start[1], step_x: 1 << 10, step_y: 1 << 10,
                first_x: bounds[0], first_y: bounds[1], last_x: bounds[2], last_y: bounds[3], bit_depth,
            })
        };
        Some([params(0)?, params(1)?])
    };

    pub(super) fn uniform_fullpel_params[T: ReconSample](
        prediction: &CompoundSubpelPlane<'_, T>, cells: &[MotionCell],
        refine: (&[[MotionVector; 2]], usize, usize), sub: (u32, u32),
        (bit_depth, interp, subblock_area): (splot_recon::BitDepth, InterpolationFilter, Option<(usize, usize)>),
        weights: (bool, i16, (usize, usize)),
    ) -> Option<[SubpelPredictParams; 2]> => {
        let cell = *cells.first()?;
        let cands = refine.0.get(..cells.len() * refine.1)?;
        if cells.iter().any(|o| *o != cell) || cands.iter().any(|o| *o != cands[0]) { return None; }
        fullpel_rect_params(prediction, cell, cell_clip_area(refine, cell, 0, subblock_area, sub), [0, 0, prediction.block_w, prediction.block_h], sub, (bit_depth, interp), weights)
    };
}
