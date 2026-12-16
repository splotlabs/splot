// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use fearless_simd::{Simd, i32x4, prelude::*};
use splot_recon::math::round2_signed_i32;
use splot_recon::{
    BilinearOverlapCarry, CompoundCells, OptflowScratch, REFINEMV_SEARCH_AREA, SearchPlane,
    derive_optflow_mv_deltas_into_with,
};

use super::*;
use crate::DecodeHeaderStateError;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct MotionCell {
    base_mvs: [MotionVector; 2],
    mvs: [[i32; 2]; 2],
}

impl MotionCell {
    #[inline]
    pub(super) fn from_optflow(base_mvs: [MotionVector; 2], delta: [[i32; 2]; 2]) -> Self {
        let c = |v: i32| v.clamp(-(1 << 17), (1 << 17) - 1);
        let mvs = core::array::from_fn(|r| {
            [
                c(base_mvs[r].row * 2 + delta[r][0]),
                c(base_mvs[r].col * 2 + delta[r][1]),
            ]
        });
        Self { base_mvs, mvs }
    }

    #[inline]
    pub(super) fn refined(base_mvs: [MotionVector; 2], delta: Option<[[i32; 2]; 2]>) -> Self {
        delta.map_or_else(
            || Self::from_refinemv(base_mvs),
            |delta| Self::from_optflow(base_mvs, delta),
        )
    }

    pub(super) fn from_refinemv(base_mvs: [MotionVector; 2]) -> Self {
        Self {
            base_mvs,
            mvs: base_mvs.map(|mv| [mv.row * 2, mv.col * 2]),
        }
    }
}

const MAX_MOTION_GRID_SUBBLOCK_SAMPLES: usize = 256;
const MAX_MOTION_GRID_SUBPEL_INTERMEDIATE: usize = 16 * (16 + 7);
type Pred = [[i32; MAX_MOTION_GRID_SUBBLOCK_SAMPLES]; 2];
type Intermediate = [i16; MAX_MOTION_GRID_SUBPEL_INTERMEDIATE];

pub(super) struct GridProgram {
    cells: CompoundCells,
    pred: Pred,
    intermediate: Intermediate,
}

impl Default for GridProgram {
    fn default() -> Self {
        Self {
            cells: CompoundCells::default(),
            pred: [[0; MAX_MOTION_GRID_SUBBLOCK_SAMPLES]; 2],
            intermediate: [0; MAX_MOTION_GRID_SUBPEL_INTERMEDIATE],
        }
    }
}

/// The refined motion at the precision of its base, with halves rounded away from the base.
#[inline]
fn stored_mvs(cell: MotionCell) -> [MotionVector; 2] {
    let round = |refined: i32, base: i32| (refined + i32::from(refined >= base * 2)) >> 1;
    core::array::from_fn(|r| {
        let ([row, col], base) = (cell.mvs[r], cell.base_mvs[r]);
        MotionVector {
            row: round(row, base.row),
            col: round(col, base.col),
        }
    })
}

fn subblock_reference_area_size(plane: PlaneId, w: usize, h: usize) -> Option<(usize, usize)> {
    (plane != PlaneId::Y || (w == 8 && h == 8)).then_some((w, h))
}

pub(super) fn tip_unit_motion_cell<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    block: &CompoundMcBlock<'_, T>,
    (at, mvs): ([i32; 2], [MotionVector; 2]),
    luma: &[LumaReference<'_, T>; 2],
) -> Result<MotionCell> {
    let Some(distances) = block.optflow_distances else {
        return Err(crate::DecodeHeaderStateError::InvalidInterTipPredictionState.into());
    };
    let mut predictions = [[0u16; 64]; 2];
    for ((luma, mv), prediction) in luma.iter().zip(mvs).zip(&mut predictions) {
        initial_luma_prediction::<_, 0>(
            backend,
            luma,
            (at, [8, 8]),
            mv,
            block.use_refinemv.then_some((mv, [8, 8])),
            prediction,
        )?;
    }
    let delta = splot_recon::optflow_unit_8x8_with(
        backend,
        predictions
            .each_ref()
            .map(|prediction| (&prediction[..], 8)),
        luma[0].bit_depth,
        distances,
        block.optflow_sad_threshold,
    );
    Ok(MotionCell::refined(mvs, delta))
}

fn fullpel_run_pairs(cells: &[MotionCell], columns: usize) -> bool {
    let fullpel = |cell: &MotionCell| {
        cell.mvs
            .as_flattened()
            .iter()
            .all(|&mv| fullpel_phase(mv, 0) == 0 || fullpel_phase(mv, 1) == 0)
    };
    cells.chunks(columns.max(1)).any(|row| {
        row.windows(2)
            .any(|pair| pair[0] == pair[1] && fullpel(&pair[0]))
    }) || cells
        .first()
        .is_some_and(|first| fullpel(first) && cells.iter().all(|cell| cell == first))
}

#[derive(Clone, Copy)]
pub(super) struct LumaReference<'a, T: ReconSample> {
    samples: ReferenceSamples<'a, T>,
    pub(super) search: Option<SearchPlane<'a, T>>,
    bit_depth: splot_recon::BitDepth,
    offset: ByteOffset,
}

impl<'a, T: ReconSample> LumaReference<'a, T> {
    pub(super) fn new(
        info: DecodedFrameInfo,
        samples: ReferenceSamples<'a, T>,
        offset: ByteOffset,
    ) -> Self {
        let scaling = samples.scaling(PlaneId::Y);
        let view = samples.plane_view(PlaneId::Y, 0, offset).ok();
        Self {
            samples,
            search: view
                .filter(|_| !scaling.is_scaled())
                .map(|view| SearchPlane::new(view, [scaling.last_x, scaling.last_y])),
            bit_depth: info.bit_depth(),
            offset,
        }
    }

    pub(super) fn pair(
        info: DecodedFrameInfo,
        block: &CompoundMcBlock<'a, T>,
        offset: ByteOffset,
    ) -> [Self; 2] {
        block
            .references
            .map(|samples| Self::new(info, samples, offset))
    }

    pub(super) const fn bit_depth(&self) -> splot_recon::BitDepth {
        self.bit_depth
    }

    fn scaling(&self) -> &'a PlaneScaling {
        self.samples.scaling(PlaneId::Y)
    }

    fn view(&self, last_row: i32) -> Result<&'a PlaneSlice<'a, T>> {
        self.samples.plane_view(PlaneId::Y, last_row, self.offset)
    }
}

pub(super) fn initial_luma_prediction<T: ReconSample, const INSET: usize>(
    backend: splot_core::simd::SimdBackend,
    luma: &LumaReference<'_, T>,
    ([x, y], [w, h]): ([i32; 2], [usize; 2]),
    mv: MotionVector,
    refinemv_area: Option<(MotionVector, [usize; 2])>,
    output: &mut [u16],
) -> Result<()> {
    let (first, block) = (
        INSET * w + INSET,
        [w, h].map(|size| size.saturating_sub(2 * INSET)),
    );
    if let Some(plane) = &luma.search {
        let start = [(x << 4) + 2 * mv.col, (y << 4) + 2 * mv.row].map(|at| at + 16 * INSET as i32);
        let [x0, y0] = start.map(|start| start >> 4);
        let unclamped = refinemv_area.is_none_or(|(candidate, size)| {
            let at = [x << 4, y << 4];
            let bounds =
                super::refinemv::unscaled_area_bounds(at, size, candidate, [0, 0], luma.scaling());
            x0 >= bounds.first_x
                && y0 >= bounds.first_y
                && x0 + block[0] as i32 <= bounds.last_x
                && y0 + block[1] as i32 <= bounds.last_y
        });
        if unclamped
            && let Some(area) = plane.area([x0, y0], block.map(|size| size + 1))
            && let Some(output) = output.get_mut(first..)
            && splot_recon::bilinear_area_with(
                backend,
                area,
                block,
                start.map(|start| (start & 15) as u8),
                output,
                w,
            )
        {
            return Ok(());
        }
    }
    let scaling = luma.scaling().with_mv(x, y, mv.row, mv.col, 0, 0);
    let bounds = refinemv_area.map(|(candidate, size)| {
        if scaling.is_scaled() {
            return super::refinemv::scaled_area_bounds([x, y], size, candidate, &scaling);
        }
        super::refinemv::unscaled_area_bounds([x << 4, y << 4], size, candidate, [0, 0], &scaling)
    });
    let params = SubpelPredictParams {
        interp: InterpolationFilter::Bilinear,
        w: block[0],
        h: block[1],
        start_x: scaling.start_x + INSET as i32 * scaling.step_x,
        start_y: scaling.start_y + INSET as i32 * scaling.step_y,
        step_x: scaling.step_x,
        step_y: scaling.step_y,
        first_x: bounds.map_or(0, |bounds| bounds.first_x),
        first_y: bounds.map_or(0, |bounds| bounds.first_y),
        last_x: bounds.map_or(scaling.last_x, |bounds| bounds.last_x),
        last_y: bounds.map_or(scaling.last_y, |bounds| bounds.last_y),
        bit_depth: luma.bit_depth,
    };
    let view = luma.view(subpel_last_reference_row(&params))?;
    let available = output.len();
    let output = output
        .get_mut(first..)
        .ok_or(ReconError::BufferLengthMismatch {
            expected: first,
            actual: available,
        })?;
    if splot_recon::subpel_predict_bilinear_u8_with(backend, view, &params, output, w) {
        return Ok(());
    }
    subpel_predict_block_strided_into_with(backend, view, &params, output, w).map_err(Into::into)
}

/// The first column and row, in 1/16 samples, of the search window of the unit at `at`.
#[inline]
pub(super) fn search_start([x, y]: [i32; 2], candidate: MotionVector) -> [i32; 2] {
    let start = |at: i32, mv: i32| (at << 4) + 2 * (mv - super::refinemv::SEARCH_PADDING);
    [start(x, candidate.col), start(y, candidate.row)]
}

pub(super) fn search_windows<T: ReconSample, P: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    luma: &[LumaReference<'_, T>; 2],
    (at, size): ([i32; 2], [usize; 2]),
    candidates: [MotionVector; 2],
    allow_center: bool,
    windows: [&mut [P; REFINEMV_SEARCH_AREA]; 2],
) -> Result<(i32, i32)> {
    let [Some(first), Some(second)] = [&luma[0].search, &luma[1].search] else {
        return Err(crate::DecodeHeaderStateError::InvalidInterBlockModeState.into());
    };
    splot_recon::refinemv_search_windows_with(
        backend,
        [first, second],
        candidates.map(|mv| search_start(at, mv)),
        size,
        allow_center,
        luma[0].bit_depth,
        windows,
    )
    .ok_or_else(|| crate::DecodeHeaderStateError::InvalidBlockGeometry.into())
}

type GridPlane<'a, 'b, T> = ([&'a PlaneSlice<'b, T>; 2], &'a mut [T], usize);

pub(super) struct MotionGridPass<'a, 'b, T: ReconSample> {
    pub(super) backend: splot_core::simd::SimdBackend,
    pub(super) info: DecodedFrameInfo,
    pub(super) block: &'a CompoundMcBlock<'b, T>,
    pub(super) cells: &'a [MotionCell],
    changes: &'a [u32],
    pub(super) candidates: &'a [[MotionVector; 2]],
    pub(super) columns: usize,
    pub(super) fullpel_runs: bool,
    pub(super) check_uniform: bool,
    pub(super) cwp_weight: i16,
    pub(super) offset: ByteOffset,
}

impl<T: ReconSample> MotionGridPass<'_, '_, T> {
    pub(super) fn visible_rect(
        &self,
        plane: PlaneId,
        (sub_x, sub_y): (u32, u32),
    ) -> Result<(PlaneRect, bool)> {
        let storage = self.info.storage_luma_size();
        let (x, y, w, h) = self.block.rect.plane_rect(plane, sub_x, sub_y);
        let visible = (
            w.min(storage.width().div_ceil(1 << sub_x).saturating_sub(x)),
            h.min(storage.height().div_ceil(1 << sub_y).saturating_sub(y)),
        );
        Ok((
            PlaneRect::new(x, y, visible.0, visible.1)?,
            visible != (w, h),
        ))
    }

    pub(super) fn run_planes<const RUNS: bool, const TIP: bool>(
        &self,
        sink: &mut CurrentFrameSurface<'_, '_, T>,
        luma_cell: (usize, usize),
        chroma_cell: Option<(usize, usize)>,
        program: &mut GridProgram,
    ) -> Result<()> {
        let (luma_rect, edge) = self.visible_rect(PlaneId::Y, (0, 0))?;
        let luma = sink
            .rect_mut(PlaneId::Y, luma_rect)
            .ok_or(DecodeHeaderStateError::InvalidBlockGeometry)?;
        self.dispatch_cell::<RUNS, TIP>(
            luma_cell,
            PlaneId::Y,
            [luma, (&mut [][..], 0)],
            program,
            edge,
        )?;
        let Some(chroma_cell) = chroma_cell else {
            return Ok(());
        };
        let [_, (_, sub_x, sub_y), _] = super::mc_planes(self.info.pixel_format());
        if self.block.sub8x8_chroma {
            for plane in [PlaneId::U, PlaneId::V] {
                super::predict_plane(
                    self.backend,
                    sink,
                    self.block.references[0],
                    plane,
                    self.block.rect,
                    self.block.mvs[0],
                    self.block.interp,
                    (sub_x, sub_y),
                    self.offset,
                )?;
            }
            return Ok(());
        }
        let (chroma_rect, edge) = self.visible_rect(PlaneId::U, (sub_x, sub_y))?;
        let chroma = sink
            .chroma_rects_mut(chroma_rect)
            .ok_or(DecodeHeaderStateError::InvalidBlockGeometry)?;
        self.dispatch_cell::<RUNS, TIP>(chroma_cell, PlaneId::U, chroma, program, edge)
    }

    fn dispatch_cell<const RUNS: bool, const TIP: bool>(
        &self,
        cell: (usize, usize),
        plane: PlaneId,
        outputs: [(&mut [T], usize); 2],
        program: &mut GridProgram,
        edge: bool,
    ) -> Result<()> {
        if TIP {
            return match (RUNS, cell) {
                (false, (8, 8)) => self.plane::<8, 8, false, true>(plane, outputs, program, edge),
                (false, (4, 8)) => self.plane::<4, 8, false, true>(plane, outputs, program, edge),
                (false, (4, 4)) => self.plane::<4, 4, false, true>(plane, outputs, program, edge),
                (true, (16, 16)) => self.plane::<16, 16, true, true>(plane, outputs, program, edge),
                (true, (8, 16)) => self.plane::<8, 16, true, true>(plane, outputs, program, edge),
                (true, (8, 8)) => self.plane::<8, 8, true, true>(plane, outputs, program, edge),
                _ => Err(DecodeHeaderStateError::InvalidBlockGeometry.into()),
            };
        }
        match cell {
            (4, 4) => self.plane::<4, 4, RUNS, false>(plane, outputs, program, edge),
            (4, 8) => self.plane::<4, 8, RUNS, false>(plane, outputs, program, edge),
            (8, 4) => self.plane::<8, 4, RUNS, false>(plane, outputs, program, edge),
            (8, 8) => self.plane::<8, 8, RUNS, false>(plane, outputs, program, edge),
            (4, 16) => self.plane::<4, 16, RUNS, false>(plane, outputs, program, edge),
            (8, 16) => self.plane::<8, 16, RUNS, false>(plane, outputs, program, edge),
            (16, 8) => self.plane::<16, 8, RUNS, false>(plane, outputs, program, edge),
            (16, 16) => self.plane::<16, 16, RUNS, false>(plane, outputs, program, edge),
            _ => Err(DecodeHeaderStateError::InvalidBlockGeometry.into()),
        }
    }

    pub(super) fn plane<const W: usize, const H: usize, const RUNS: bool, const TIP: bool>(
        &self,
        plane: PlaneId,
        outputs: [(&mut [T], usize); 2],
        program: &mut GridProgram,
        edge: bool,
    ) -> Result<()> {
        if edge {
            self.plane_edge([W, H], [RUNS, TIP], plane, outputs, program)
        } else {
            self.plane_interior::<W, H, RUNS, TIP>(plane, outputs, program)
        }
    }

    #[inline]
    #[expect(clippy::type_complexity)]
    fn prepare_plane(
        &self,
        [w, h]: [usize; 2],
        [runs_flag, tip, edge_flag]: [bool; 3],
        plane: PlaneId,
    ) -> Result<(
        CompoundSubpelPlane<'_, T>,
        Option<[&PlaneSlice<'_, T>; 2]>,
        (u32, u32),
        (usize, usize),
        [usize; 2],
        Option<[usize; 2]>,
        Option<(usize, usize)>,
    )> {
        let unit = if runs_flag { 16 } else { 8 };
        let sub = if tip {
            (u32::from(w < unit), u32::from(h < unit))
        } else if plane == PlaneId::Y {
            (0, 0)
        } else {
            let [_, (_, sub_x, sub_y), _] = super::mc_planes(self.info.pixel_format());
            (sub_x, sub_y)
        };
        let prediction =
            super::compound_subpel_plane(self.block, plane, sub.0, sub.1, self.offset)?;
        let (block_w, block_h) = (prediction.block_w, prediction.block_h);
        if tip {
            if prediction.scalings.into_iter().any(PlaneScaling::is_scaled) {
                return Err(DecodeHeaderStateError::InvalidInterTipPredictionState.into());
            }
            if self.columns == 0
                || self.candidates.len() != self.cells.len()
                || block_w != self.columns * w
                || block_h * self.columns != self.cells.len() * h
            {
                return Err(DecodeHeaderStateError::InvalidBlockGeometry.into());
            }
        } else if !block_w.is_multiple_of(w) || !block_h.is_multiple_of(h) {
            return Err(DecodeHeaderStateError::InvalidBlockGeometry.into());
        }
        let second = (plane == PlaneId::U)
            .then(|| {
                super::compound_plane_views(
                    self.block,
                    PlaneId::V,
                    prediction.scalings,
                    block_h,
                    self.offset,
                )
            })
            .transpose()?;
        let storage = self.info.storage_luma_size();
        let frame = (
            storage.width().div_ceil(1 << sub.0),
            storage.height().div_ceil(1 << sub.1),
        );
        let visible = [
            block_w.min(frame.0.saturating_sub(prediction.plane_x)),
            block_h.min(frame.1.saturating_sub(prediction.plane_y)),
        ];
        if edge_flag != (visible != [block_w, block_h]) {
            return Err(DecodeHeaderStateError::InvalidBlockGeometry.into());
        }
        let subblock_area = (!tip)
            .then(|| subblock_reference_area_size(plane, w, h))
            .flatten();
        let area = (!tip)
            .then(|| match (self.block.use_refinemv, subblock_area) {
                (true, _) => Some([16 >> sub.0, 16 >> sub.1]),
                (false, Some((aw, ah))) => Some([aw, ah]),
                (false, None) => None,
            })
            .flatten();
        Ok((prediction, second, sub, frame, visible, area, subblock_area))
    }

    #[inline(never)]
    fn plane_interior<const W: usize, const H: usize, const RUNS: bool, const TIP: bool>(
        &self,
        plane: PlaneId,
        mut outputs: [(&mut [T], usize); 2],
        program: &mut GridProgram,
    ) -> Result<()> {
        let (prediction, second, sub, frame, _, area, subblock_area) =
            self.prepare_plane([W, H], [RUNS, TIP, false], plane)?;
        let (block_w, block_h) = (prediction.block_w, prediction.block_h);
        let bit_depth = self.info.bit_depth();
        let block_candidates = self.block.mvs;
        let refine = if TIP {
            (self.candidates, 1, if RUNS { 16 } else { 8 })
        } else if self.block.use_refinemv {
            (core::slice::from_ref(&block_candidates), 0, 16)
        } else {
            (&[][..], 0, 0)
        };
        let weights = (self.check_uniform, self.cwp_weight, frame);
        let fullpel = (bit_depth, self.block.interp, subblock_area);
        let views = [Some(prediction.views), second];
        let sparse = TIP && !RUNS && W == H && W <= 8 && !self.changes.is_empty();
        let base = if sparse {
            self.cells.first().map_or(&[][..], core::slice::from_ref)
        } else {
            self.cells
        };
        let mut filled = false;
        if self.fullpel_runs
            && let Some([params0, params1]) =
                uniform_fullpel_params(&prediction, base, refine, sub, fullpel, weights)
        {
            let whole = |v: Option<[&PlaneSlice<'_, T>; 2]>, (out, s): &mut (&mut [T], usize)| {
                v.map_or(Ok(true), |[first, second]| {
                    subpel_predict_block_compound_average_fast_validated_strided_into_with(
                        self.backend,
                        first,
                        &params0,
                        second,
                        &params1,
                        self.cwp_weight,
                        out,
                        *s,
                    )
                })
            };
            let [first, second] = &mut outputs;
            if whole(views[0], first)? && whole(views[1], second)? {
                if !sparse {
                    return Ok(());
                }
                filled = true;
            }
        }
        let GridProgram {
            cells: program,
            pred,
            intermediate,
        } = program;
        program.clear();
        let cell_in = CellInputs {
            bit_depth,
            interp: self.block.interp,
            cwp_weight: self.cwp_weight,
            frame: self.check_uniform.then_some(frame),
        };
        let run = |program: &mut CompoundCells,
                   outputs: &mut [(&mut [T], usize); 2],
                   pred: &mut Pred,
                   intermediate: &mut Intermediate|
         -> Result<()> {
            let [first, second] = outputs;
            let planes = [(views[0], first), (views[1], second)]
                .map(|(v, (out, s))| Some((v?, &mut **out, *s)));
            run_program::<_, W>(self.backend, program, planes, &cell_in, pred, intermediate)?;
            program.clear();
            Ok(())
        };
        let place = {
            #[inline(always)]
            |cell, cand, unit| {
                splot_core::with_simd!(self.backend, simd => {
                    unscaled_cell_placements(simd, &prediction, cell, cand, unit, sub)
                })
            }
        };
        if TIP && !RUNS && W == H && W <= 8 && filled {
            let accepted = self.changes.iter().enumerate().all(|(y, &mask)| {
                let mut pending = mask;
                while pending != 0 {
                    let x = pending.trailing_zeros() as usize;
                    pending &= pending - 1;
                    let index = y * self.columns + x;
                    let (row, col) = (y * H, x * W);
                    let unit = [col, row, W, H];
                    let placements = place(self.cells[index], self.candidates[index], unit);
                    if !program.push([row, col], placements, (W, cell_in.frame)) {
                        return false;
                    }
                }
                true
            });
            if accepted {
                return run(program, &mut outputs, pred, intermediate);
            }
            program.clear();
        }
        let origin = [prediction.plane_x, prediction.plane_y].map(|v| (v as i32) << 4);
        let mut bounds = prediction.scalings.map(|s| [0, 0, s.last_x, s.last_y]);
        let (runs, luma, columns) = (RUNS && self.fullpel_runs, views[1].is_none(), self.columns);
        let row_len = block_w / W;
        for cell_row in 0..block_h / H {
            let row = cell_row * H;
            let mut merged = [0, u64::from(RUNS && luma).wrapping_neg()];
            if runs {
                let [(first, first_stride), (second, second_stride)] = &mut outputs;
                let second =
                    views[1].map(|v| (v, &mut second[row * *second_stride..], *second_stride));
                let found = predict_fullpel_runs(
                    self.backend,
                    &prediction,
                    self.cells,
                    refine,
                    cell_row * columns,
                    [row, W, H],
                    sub,
                    fullpel,
                    weights,
                    &mut first[row * *first_stride..],
                    *first_stride,
                    second,
                )?;
                merged = [merged[0] | found[0], merged[1] | found[1]];
            }
            let row_base = cell_row * columns;
            let row_cells = self.cells.get(row_base..row_base + row_len).ok_or(
                ReconError::ArithmeticOverflow {
                    context: "motion-grid cell lookup",
                },
            )?;
            let row_candidates = if TIP {
                self.candidates.get(row_base..row_base + row_len).ok_or(
                    ReconError::ArithmeticOverflow {
                        context: "motion-grid candidate lookup",
                    },
                )?
            } else {
                &[]
            };
            for (cell_col, &cell) in row_cells.iter().enumerate() {
                let col = cell_col * W;
                if !TIP
                    && let Some([area_w, area_h]) = area
                    && ((col & (area_w - 1)) == 0 || cell_col == 0)
                {
                    update_area_bounds(
                        &mut bounds,
                        &prediction.scalings,
                        block_candidates,
                        origin,
                        ([col, row], [area_w, area_h], [block_w, block_h]),
                        sub,
                    );
                }
                let skip = if RUNS {
                    merged.map(|mask| mask >> cell_col.min(63) & 1 != 0)
                } else {
                    [false, luma]
                };
                if RUNS && skip == [true; 2] {
                    continue;
                }
                let placements = if TIP {
                    let Some(&cand) = row_candidates.get(cell_col) else {
                        return Err(DecodeHeaderStateError::InvalidBlockGeometry.into());
                    };
                    place(cell, cand, [col, row, W, H])
                } else {
                    let at = [
                        origin[0] + ((col as i32) << 4),
                        origin[1] + ((row as i32) << 4),
                    ];
                    core::array::from_fn(|r| (unscaled_cell_start(at, cell.mvs[r], sub), bounds[r]))
                };
                if W == H && W <= 8 && (!RUNS || skip == [false, luma]) {
                    let edges = (W, cell_in.frame);
                    if !program.push([row, col], placements, edges) {
                        run(program, &mut outputs, pred, intermediate)?;
                        program.push([row, col], placements, edges);
                    }
                    continue;
                }
                let params = placements.map(|placement| {
                    unscaled_cell_params(placement, [W, H], (bit_depth, self.block.interp))
                });
                for ((views, (output, stride)), skip) in
                    views.into_iter().zip(outputs.iter_mut()).zip(skip)
                {
                    let (Some(views), Some(output), false) =
                        (views, output.get_mut(row * *stride + col..), skip)
                    else {
                        continue;
                    };
                    predict_cell(
                        self.backend,
                        views,
                        &params,
                        &cell_in,
                        pred,
                        intermediate,
                        output,
                        *stride,
                    )?;
                }
            }
        }
        run(program, &mut outputs, pred, intermediate)
    }

    #[cold]
    #[inline(never)]
    fn plane_edge(
        &self,
        [w, h]: [usize; 2],
        [runs_flag, tip]: [bool; 2],
        plane: PlaneId,
        mut outputs: [(&mut [T], usize); 2],
        program: &mut GridProgram,
    ) -> Result<()> {
        let (prediction, second, sub, frame, visible, area, _) =
            self.prepare_plane([w, h], [runs_flag, tip, true], plane)?;
        let (block_w, block_h) = (prediction.block_w, prediction.block_h);
        let bit_depth = self.info.bit_depth();
        let block_candidates = self.block.mvs;
        let views = [Some(prediction.views), second];
        let GridProgram {
            pred, intermediate, ..
        } = program;
        let cell_in = CellInputs {
            bit_depth,
            interp: self.block.interp,
            cwp_weight: self.cwp_weight,
            frame: self.check_uniform.then_some(frame),
        };
        let origin = [prediction.plane_x, prediction.plane_y].map(|v| (v as i32) << 4);
        let mut bounds = prediction.scalings.map(|s| [0, 0, s.last_x, s.last_y]);
        let row_len = block_w / w;
        for cell_row in 0..block_h / h {
            let row = cell_row * h;
            if row >= visible[1] {
                break;
            }
            let row_base = cell_row * self.columns;
            let row_cells = self.cells.get(row_base..row_base + row_len).ok_or(
                ReconError::ArithmeticOverflow {
                    context: "motion-grid cell lookup",
                },
            )?;
            let row_candidates = if tip {
                self.candidates.get(row_base..row_base + row_len).ok_or(
                    ReconError::ArithmeticOverflow {
                        context: "motion-grid candidate lookup",
                    },
                )?
            } else {
                &[]
            };
            for (cell_col, &cell) in row_cells.iter().enumerate() {
                let col = cell_col * w;
                if col >= visible[0] {
                    break;
                }
                if !tip
                    && let Some([aw, ah]) = area
                    && ((col & (aw - 1)) == 0 || cell_col == 0)
                {
                    update_area_bounds(
                        &mut bounds,
                        &prediction.scalings,
                        block_candidates,
                        origin,
                        ([col, row], [aw, ah], [block_w, block_h]),
                        sub,
                    );
                }
                let placements = if tip {
                    let Some(&cand) = row_candidates.get(cell_col) else {
                        return Err(DecodeHeaderStateError::InvalidBlockGeometry.into());
                    };
                    let unit = [col, row, w, h];
                    splot_core::with_simd!(self.backend, simd => {
                        unscaled_cell_placements(simd, &prediction, cell, cand, unit, sub)
                    })
                } else {
                    let at = [
                        origin[0] + ((col as i32) << 4),
                        origin[1] + ((row as i32) << 4),
                    ];
                    core::array::from_fn(|r| (unscaled_cell_start(at, cell.mvs[r], sub), bounds[r]))
                };
                let params = placements
                    .map(|p| unscaled_cell_params(p, [w, h], (bit_depth, self.block.interp)));
                let clipped = col + w > visible[0] || row + h > visible[1];
                for (v, (out, stride)) in views.into_iter().zip(outputs.iter_mut()) {
                    let (Some(v), Some(out)) = (v, out.get_mut(row * *stride + col..)) else {
                        continue;
                    };
                    if clipped {
                        predict_edge_cell(
                            self.backend,
                            v,
                            &params,
                            &cell_in,
                            (pred, intermediate),
                            ([visible[0] - col, visible[1] - row], out, *stride),
                        )?;
                    } else {
                        predict_cell(
                            self.backend,
                            v,
                            &params,
                            &cell_in,
                            pred,
                            intermediate,
                            out,
                            *stride,
                        )?;
                    }
                }
            }
        }
        Ok(())
    }
}

#[inline]
fn update_area_bounds(
    bounds: &mut [[i32; 4]; 2],
    scalings: &[PlaneScaling; 2],
    block_candidates: [MotionVector; 2],
    origin: [i32; 2],
    ([col, row], [area_w, area_h], [block_w, block_h]): ([usize; 2], [usize; 2], [usize; 2]),
    sub: (u32, u32),
) {
    let (area_x, area_y) = (col & !(area_w - 1), row & !(area_h - 1));
    let size = [area_w.min(block_w - area_x), area_h.min(block_h - area_y)];
    let at = [
        origin[0] + ((area_x as i32) << 4),
        origin[1] + ((area_y as i32) << 4),
    ];
    for ((b, s), cand) in bounds.iter_mut().zip(scalings).zip(block_candidates) {
        let a = super::refinemv::unscaled_area_bounds(at, size, cand, [sub.0, sub.1], s);
        *b = [a.first_x, a.first_y, a.last_x, a.last_y];
    }
}

struct CellInputs {
    bit_depth: splot_recon::BitDepth,
    interp: InterpolationFilter,
    cwp_weight: i16,
    /// The plane size of implicit masks.
    frame: Option<(usize, usize)>,
}

fn run_program<T: ReconSample, const SIZE: usize>(
    backend: splot_core::simd::SimdBackend,
    program: &mut CompoundCells,
    mut planes: [Option<GridPlane<'_, '_, T>>; 2],
    cell_in: &CellInputs,
    pred: &mut Pred,
    intermediate: &mut Intermediate,
) -> Result<()> {
    if program.is_empty() {
        return Ok(());
    }
    let written = splot_recon::subpel_compound_cells_with(
        backend,
        planes.each_mut().map(|plane| {
            let (views, output, stride) = plane.as_mut()?;
            Some((*views, &mut **output, *stride))
        }),
        cell_in.interp,
        SIZE,
        program,
        (cell_in.cwp_weight, cell_in.bit_depth),
    );
    for (plane, written) in planes.into_iter().zip(written) {
        let Some((views, output, stride)) = plane else {
            continue;
        };
        let stored = |index: usize| {
            written
                .get(index / 64)
                .is_some_and(|bits| bits >> (index % 64) & 1 != 0)
        };
        for index in (0..program.len()).filter(|&index| !stored(index)) {
            let Some(([row, col], placements)) = program.get(index) else {
                continue;
            };
            let params = placements.map(|placement| {
                unscaled_cell_params(placement, [SIZE; 2], (cell_in.bit_depth, cell_in.interp))
            });
            predict_cell(
                backend,
                views,
                &params,
                cell_in,
                pred,
                intermediate,
                &mut output[row * stride + col..],
                stride,
            )?;
        }
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn predict_edge_cell<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    views: [&PlaneSlice<'_, T>; 2],
    params: &[SubpelPredictParams; 2],
    cell_in: &CellInputs,
    (pred, intermediate): (&mut Pred, &mut Intermediate),
    (visible, output, stride): ([usize; 2], &mut [T], usize),
) -> Result<()> {
    let (w, h) = (params[0].w, params[0].h);
    let mut staged = [T::default(); MAX_MOTION_GRID_SUBBLOCK_SAMPLES];
    predict_cell(
        backend,
        views,
        params,
        cell_in,
        pred,
        intermediate,
        &mut staged,
        w,
    )?;
    let width = w.min(visible[0]);
    for (src, dst) in staged
        .chunks_exact(w)
        .zip(output.chunks_mut(stride))
        .take(h.min(visible[1]))
    {
        dst[..width].copy_from_slice(&src[..width]);
    }
    Ok(())
}

#[expect(clippy::too_many_arguments)]
#[expect(clippy::inline_always)]
#[inline(always)]
fn predict_cell<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    views: [&PlaneSlice<'_, T>; 2],
    params: &[SubpelPredictParams; 2],
    cell_in: &CellInputs,
    pred: &mut Pred,
    intermediate: &mut Intermediate,
    output: &mut [T],
    output_stride: usize,
) -> Result<()> {
    let (width, height) = (params[0].w, params[0].h);
    let starts = params
        .each_ref()
        .map(|params| [params.start_x, params.start_y]);
    let Some(frame) = cell_in
        .frame
        .filter(|&frame| !splot_recon::cells_inside(starts, [width, height], frame))
    else {
        return Ok(super::predict_compound_average_into(
            backend,
            views,
            params,
            cell_in.cwp_weight,
            Some(&mut pred[0]),
            Some(intermediate),
            output,
            output_stride,
        )?);
    };
    let [pred0, pred1] = pred;
    for ((view, pred), params) in views
        .into_iter()
        .zip([&mut *pred0, &mut *pred1])
        .zip(params)
    {
        subpel_predict_block_compound_intermediate_into_with(
            backend,
            view,
            params,
            Some(intermediate),
            &mut pred[..width * height],
            width,
        )?;
    }
    Ok(super::blend::blend_nonuniform_implicit_mask(
        backend,
        &pred0[..width * height],
        &pred1[..width * height],
        (cell_in.bit_depth, width),
        starts,
        frame,
        output,
        output_stride,
    )?)
}

/// Both references' placements of the unscaled unit `[col, row, width, height]` of the plane.
#[expect(clippy::inline_always)]
#[inline(always)]
fn unscaled_cell_placements<S: Simd, T: ReconSample>(
    simd: S,
    prediction: &CompoundSubpelPlane<'_, T>,
    cell: MotionCell,
    candidates: [MotionVector; 2],
    [col, row, width, height]: [usize; 4],
    (sub_x, sub_y): (u32, u32),
) -> [CellPlacement; 2] {
    let lanes = |[a, b]: [[i32; 2]; 2]| i32x4::load_array(simd, [a[0], a[1], b[0], b[1]]);
    let both = |x: usize, y: usize| lanes([[x as i32, y as i32]; 2]);
    let whole = lanes([[sub_x as i32 - 1, sub_y as i32 - 1]; 2]);
    let halves = |vectors: i32x4<S>| vectors + (vectors & whole);
    let mvs = halves(lanes(cell.mvs.map(|[row, col]| [col, row])));
    let origin = both(prediction.plane_x + col, prediction.plane_y + row) << 4;
    let starts = ((origin + ((mvs + (mvs >> 31) + 1) >> 1)) << 6) + 32;
    let at = (origin + halves(lanes(candidates.map(|mv| [mv.col, mv.row])))) >> 4;
    let pad = |size: usize| if size == 4 { 1 } else { 3 };
    let pads = both(pad(width), pad(height));
    let last = lanes(prediction.scalings.each_ref().map(|s| [s.last_x, s.last_y]));
    let clamp = |at: i32x4<S>| at.max(0).min(last);
    let (starts, first, last) = (
        *starts,
        *clamp(at - pads),
        *clamp(at + pads + both(width, height)),
    );
    [0, 2].map(|r| {
        (
            [starts[r], starts[r + 1]],
            [first[r], first[r + 1], last[r], last[r + 1]],
        )
    })
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn unscaled_cell_start(
    [x16, y16]: [i32; 2],
    [mv_row, mv_col]: [i32; 2],
    (sub_x, sub_y): (u32, u32),
) -> [i32; 2] {
    let (row, col) = (
        round2_signed_sub(mv_row, sub_y),
        round2_signed_sub(mv_col, sub_x),
    );
    [((x16 + col) << 6) + 32, ((y16 + row) << 6) + 32]
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn unscaled_cell_params(
    ([start_x, start_y], [first_x, first_y, last_x, last_y]): CellPlacement,
    [width, height]: [usize; 2],
    (bit_depth, interp): (splot_recon::BitDepth, InterpolationFilter),
) -> SubpelPredictParams {
    SubpelPredictParams {
        interp,
        w: width,
        h: height,
        start_x,
        start_y,
        step_x: 1 << 10,
        step_y: 1 << 10,
        first_x,
        first_y,
        last_x,
        last_y,
        bit_depth,
    }
}

#[inline]
fn round2_signed_sub(mv: i32, sub: u32) -> i32 {
    (mv + (((1 << sub) >> 1) & !(mv >> 31))) >> sub
}

#[inline]
fn fullpel_phase(mv: i32, sub: u32) -> u32 {
    ((mv.unsigned_abs() + ((1 << sub) >> 1)) >> sub) & 15
}

#[inline]
fn fullpel_motion(mvs: [[i32; 2]; 2], sub_x: u32, sub_y: u32) -> bool {
    mvs.iter()
        .all(|mv| fullpel_phase(mv[0], sub_y) | fullpel_phase(mv[1], sub_x) == 0)
}

mod fullpel_runs;
mod refined;
mod tip_units;

use fullpel_runs::{predict_fullpel_runs, uniform_fullpel_params};
pub use refined::RefinedUnits;
pub(crate) use refined::{predict_refined_block, refine_block_units};
pub(crate) use tip_units::{TipUnits, predict_tip_units, refine_tip_units};

#[cfg(test)]
#[path = "optflow_run_tests.rs"]
mod run_tests;

#[cfg(test)]
mod tests {

    use super::super::blend::blend_nonuniform_implicit_mask;
    use super::*;
    use crate::prediction::inter::mv_scaling::derive_plane_scaling;

    #[test]
    fn stored_motion_rounds_halves_away_from_its_base() {
        for (base, refined) in (-40..=40).flat_map(|b| (-200..=200).map(move |r| (b, r))) {
            let mv = MotionVector {
                row: base,
                col: -base,
            };
            let cell = MotionCell {
                base_mvs: [mv; 2],
                mvs: [[refined, -refined]; 2],
            };
            let row = base + round2_signed_i32(refined - base * 2, 1);
            assert_eq!(stored_mvs(cell), [MotionVector { row, col: -row }; 2]);
        }
    }

    #[test]
    fn subsampling_rounding_matches_round2_signed() {
        for mv in -(1 << 17)..=(1 << 17) {
            for sub in 0..=1 {
                assert_eq!(round2_signed_sub(mv, sub), round2_signed_i32(mv, sub));
            }
        }
    }

    #[test]
    fn stored_mvs_round_refined_sixteenth_pel_values_to_eighth_pel() {
        let cell = MotionCell {
            base_mvs: [
                MotionVector { row: 5, col: -5 },
                MotionVector { row: -5, col: 5 },
            ],
            mvs: [[7, -7], [-7, 7]],
        };
        assert_eq!(
            stored_mvs(cell),
            [
                MotionVector { row: 3, col: -3 },
                MotionVector { row: -3, col: 3 }
            ]
        );
    }

    /// Both references leave the frame on different sides, so a row holds
    /// all three masks; the sums exceed both clamp bounds.
    fn translational_rows_match_the_per_sample_blend<T: ReconSample>(
        bit_depth: splot_recon::BitDepth,
    ) {
        for w in [3usize, 4, 6, 8, 17, 24] {
            let (h, frame_w, frame_h) = (7usize, 20usize, 5usize);
            let pred0: Vec<i32> = (0..w * h).map(|i| (i as i32 * 7 % 900) * 48).collect();
            let pred1: Vec<i32> = (0..w * h)
                .map(|i| (i as i32 * 11 % 800) * 48 - 900)
                .collect();
            let scalings = [(-8, -24), (16, 40)].map(|(mv_row, mv_col)| {
                let (frame_w, frame_h) = (frame_w as i32, frame_h as i32);
                derive_plane_scaling(
                    0, 0, mv_row, mv_col, 0, 0, frame_w, frame_h, frame_w, frame_h,
                )
            });
            let mut output = vec![T::default(); w * h];
            crate::test_support::with_auto_backend!(backend => {
                blend_nonuniform_implicit_mask(
                    backend,
                    &pred0,
                    &pred1,
                    (bit_depth, w),
                    scalings.map(|s| [s.start_x, s.start_y]),
                    (frame_w, frame_h),
                    &mut output,
                    w,
                )
            })
            .unwrap();
            let shift = 6 + INTER_POST_ROUND;
            let inside = |(x, y): (i32, i32)| {
                i32::from((0..frame_w as i32).contains(&x) && (0..frame_h as i32).contains(&y)) * 32
            };
            for (index, sample) in output.iter().enumerate() {
                let (row, col) = ((index / w) as i32, (index % w) as i32);
                let [w0, w1] =
                    scalings.map(|s| inside(((s.start_x >> 10) + col, (s.start_y >> 10) + row)));
                let mask = w0 - w1 + 32;
                let want = ((mask * pred0[index] + (64 - mask) * pred1[index] + (1 << (shift - 1)))
                    >> shift)
                    .clamp(0, i32::from(bit_depth.max_sample())) as u16;
                assert_eq!(sample.to_u16(), want, "{bit_depth:?} {index}");
            }
            let samples: Vec<u16> = output.iter().map(|sample| sample.to_u16()).collect();
            assert!(w < 24 || samples.contains(&0) && samples.contains(&bit_depth.max_sample()));
        }
    }

    #[test]
    fn translational_implicit_mask_rows_match_the_per_sample_blend() {
        translational_rows_match_the_per_sample_blend::<u8>(splot_recon::BitDepth::Eight);
        translational_rows_match_the_per_sample_blend::<u16>(splot_recon::BitDepth::Ten);
    }

    #[test]
    fn reference_areas_keep_nominal_luma_and_chroma_subblock_sizes() {
        assert_eq!(subblock_reference_area_size(PlaneId::Y, 8, 8), Some((8, 8)));
        assert_eq!(subblock_reference_area_size(PlaneId::Y, 4, 4), None);
        assert_eq!(subblock_reference_area_size(PlaneId::U, 4, 4), Some((4, 4)));
    }
}
