// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The 8x8 or 16x16 units of a § 7.13.3.2 TIP block: refinement and cell-by-cell prediction.

use super::super::refinemv::{
    fullpel_candidates, tip_fullpel_motion_cell, tip_refinemv_optflow_motion_cell,
};
use super::*;
use crate::DecodeHeaderStateError;

mc_structs! {
    /// Refined units of one TIP block and its reusable scratch.
    #[derive(Debug, Default)]
    pub struct TipUnits {
        pub(super) cells: Vec<MotionCell>,
        pub(super) fullpel_runs: bool,
        changes: Vec<u32>,
        search: super::super::TipSearchScratch,
        program: Option<Box<GridProgram>>,
    }
}

impl core::fmt::Debug for GridProgram {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("GridProgram")
    }
}

impl TipUnits {
    pub(crate) fn row_changes(&self) -> &[u32] {
        &self.changes
    }

    #[inline(never)]
    fn index_changes(&mut self, candidates: &[[MotionVector; 2]], columns: usize) {
        let Some((&cell, &mv)) = self.cells.first().zip(candidates.first()) else {
            return;
        };
        if columns > u32::BITS as usize
            || !fullpel_candidates(mv)
            || cell != MotionCell::from_refinemv(mv)
        {
            return;
        }
        if self
            .changes
            .try_reserve(candidates.len().div_ceil(columns))
            .is_err()
        {
            return;
        }
        let mut count = 0usize;
        for (row, keys) in self.cells.chunks(columns).zip(candidates.chunks(columns)) {
            let mut mask = 0u32;
            for (col, (&item, &key)) in row.iter().zip(keys).enumerate() {
                mask |= u32::from(item != cell || key != mv) << col;
            }
            count += mask.count_ones() as usize;
            if count > candidates.len() / 2 {
                self.changes.clear();
                return;
            }
            self.changes.push(mask);
        }
    }

    #[inline]
    pub(crate) fn stored_mvs(&self, index: usize) -> Option<[MotionVector; 2]> {
        self.cells.get(index).copied().map(stored_mvs)
    }
}

mc_fns! {
    pub(crate) fn refine_tip_units[T: ReconSample](
        backend: SimdBackend, sink: &CurrentFrameSurface<'_, '_, T>, block: &CompoundMcBlock<'_, T>,
        candidates: &[[MotionVector; 2]], units: &mut TipUnits, (columns, unit_size): (usize, usize), offset: ByteOffset,
    ) -> Result<()> => {
        if candidates.is_empty() || columns == 0 { return Err(ReconError::ZeroDimension { field: "TIP compound motion grid" }.into()); }
        let TipUnits { cells, fullpel_runs, search, .. } = units;
        units.changes.clear();
        cells.clear();
        cells.try_reserve(candidates.len()).map_err(|_| ReconError::ArithmeticOverflow { context: "TIP compound motion grid" })?;
        let Some(distances) = block.optflow_distances else {
            if block.search_refinemv { search_tip_units(backend, sink, block, candidates, (cells, search), (columns, unit_size), offset)?; }
            else { cells.extend(candidates.iter().copied().map(MotionCell::from_refinemv)); }
            *fullpel_runs = candidates.iter().copied().any(fullpel_candidates) && fullpel_run_pairs(cells, columns);
            return Ok(());
        };
        let kernels = sink.kernels();
        let luma = LumaReference::pair(sink.info(), block, offset);
        let mut carries: [BilinearOverlapCarry<'_, T>; 2] = Default::default();
        let (mut sums, mut live, mut has_fullpel) = (OptflowSums::default(), 0u32, false);
        for (row, row_cands) in candidates.chunks(columns).enumerate() {
            let (at_y, mut at_x) = ((block.rect.luma_y + row * 8) as i32, block.rect.luma_x as i32);
            for &mvs in row_cands {
                let at = [at_x, at_y];
                at_x += 8;
                has_fullpel |= fullpel_candidates(mvs);
                let lane = cells.len() & 7;
                let (mvs, solve) = if let Some(unit) = tip_fullpel_motion_cell(backend, kernels, block, (at, mvs), &luma, (&mut sums, lane)) { unit }
                    else if block.search_refinemv && let Some(unit) = tip_refinemv_optflow_motion_cell(backend, kernels, block, (at, mvs), search, &luma, &mut carries, (&mut sums, lane))? { unit }
                    else { tip_unit_motion_cell(backend, block, (at, mvs), &luma, (&mut sums, lane))? };
                live |= u32::from(solve) << lane;
                cells.push(MotionCell::from_refinemv(mvs));
                if live != 0 && (lane == 7 || cells.len() == candidates.len()) {
                    let solved = splot_recon::solve_optflow_units_with(backend, &sums, distances);
                    for (lane, cell) in (0..=lane).rev().zip(cells.iter_mut().rev()).filter(|(lane, _)| live >> lane & 1 != 0) {
                        *cell = MotionCell::from_optflow(cell.base_mvs, splot_recon::optflow_unit_delta(&solved, lane));
                    }
                    live = 0;
                }
            }
        }
        *fullpel_runs = has_fullpel && fullpel_run_pairs(cells, columns);
        if *fullpel_runs && unit_size == 8 {
            units.index_changes(candidates, columns);
        }
        Ok(())
    };

    #[inline(never)]
    fn search_tip_units[T: ReconSample](
        backend: SimdBackend, sink: &CurrentFrameSurface<'_, '_, T>, block: &CompoundMcBlock<'_, T>,
        candidates: &[[MotionVector; 2]], (cells, search): (&mut Vec<MotionCell>, &mut super::super::refinemv::TipSearchScratch),
        (columns, unit_size): (usize, usize), offset: ByteOffset,
    ) -> Result<()> => {
        let kernels = sink.kernels();
        let luma = LumaReference::pair(sink.info(), block, offset);
        for (row, row_cands) in candidates.chunks(columns).enumerate() {
            for (col, &mvs) in row_cands.iter().enumerate() {
                let at = [block.rect.luma_x + col * unit_size, block.rect.luma_y + row * unit_size].map(|v| v as i32);
                let out = super::super::refinemv::search_unit(backend, kernels, &luma, (at, [unit_size; 2]), (mvs, !block.refinemv_switchable), &mut search.windows, &mut search.predictions)?.0;
                cells.push(MotionCell::from_refinemv(out));
            }
        }
        Ok(())
    };

    pub(crate) fn predict_tip_units[T: ReconSample](
        backend: SimdBackend, sink: &mut CurrentFrameSurface<'_, '_, T>, block: &CompoundMcBlock<'_, T>,
        candidates: &mut Vec<[MotionVector; 2]>, units: &mut TipUnits, (columns, unit_size): (usize, usize), offset: ByteOffset,
    ) -> Result<()> => {
        let CompoundBlend::Average { implicit_mask, cwp_weight } = block.blend else {
            return Err(DecodeHeaderStateError::InvalidInterTipPredictionState.into());
        };
        debug_assert!(block.warp_params.iter().all(Option::is_none));
        let info = sink.info();
        let pass = MotionGridPass {
            changes: &units.changes,
            backend, info, block, cells: &units.cells, candidates, columns,
            fullpel_runs: units.fullpel_runs, check_uniform: implicit_mask && cwp_weight == CWP_EQUAL, cwp_weight, offset,
        };
        let program = units.program.get_or_insert_default();
        let [_, (_, sx, sy), _] = super::super::mc_planes(info.pixel_format());
        let chroma = block.has_chroma.then_some((unit_size >> sx, unit_size >> sy));
        match unit_size {
            8 => pass.run_planes::<false, true>(sink, (8, 8), chroma, program),
            16 => pass.run_planes::<true, true>(sink, (16, 16), chroma, program),
            _ => Err(DecodeHeaderStateError::InvalidBlockGeometry.into()),
        }
    };
}
