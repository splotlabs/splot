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
    mc_fns! {
        pub(crate) fn row_changes(&self) -> &[u32] => &self.changes;
        #[inline(never)]
        fn index_changes(&mut self, backend: SimdBackend, candidates: &[[MotionVector; 2]], columns: usize) => {
            let Some((&cell, &mv)) = self.cells.first().zip(candidates.first()) else { return; };
            if columns == 0 || columns > u32::BITS as usize || !fullpel_candidates(mv) || cell != MotionCell::from_refinemv(mv) { return; }
            if self.changes.try_reserve(candidates.len().div_ceil(columns)).is_err() { return; }
            splot_core::with_simd!(backend, simd => splot_core::in_scope!(simd, {
                let mv4 = |m: [MotionVector; 2]| i32x4::simd_from(simd, [m[0].row, m[0].col, m[1].row, m[1].col]);
                let cell8 = |c: MotionCell| simd.combine_i32x4(mv4(c.base_mvs), i32x4::from_slice(simd, c.mvs.as_flattened()));
                let (target_cell, target_mv, zero8, zero4) = (cell8(cell), mv4(mv), i32x8::splat(simd, 0), i32x4::splat(simd, 0));
                let mut count = 0usize;
                for (row, keys) in self.cells.chunks(columns).zip(candidates.chunks(columns)) {
                    let mut mask = 0u32;
                    for (col, (&item, &key)) in row.iter().zip(keys).enumerate() {
                        let changed = (cell8(item) ^ target_cell).simd_ne(zero8).any_true() || (mv4(key) ^ target_mv).simd_ne(zero4).any_true();
                        mask |= u32::from(changed) << col;
                    }
                    count += mask.count_ones() as usize;
                    if count > candidates.len() / 2 { self.changes.clear(); return; }
                    self.changes.push(mask);
                }
            }));
        };
        #[inline]
        pub(crate) fn stored_mvs(&self, index: usize) -> Option<[MotionVector; 2]> => self.cells.get(index).copied().map(stored_mvs);
    }
}

mc_fns! {
    pub(crate) fn refine_tip_units[T: ReconSample](
        backend: SimdBackend, sink: &CurrentFrameSurface<'_, T>, block: &CompoundMcBlock<'_, T>,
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
                let (mvs, solve) = if let Some(unit) = tip_fullpel_motion_cell(backend, block, (at, mvs), &luma, (&mut sums, lane)) { unit }
                    else if block.search_refinemv && let Some(unit) = tip_refinemv_optflow_motion_cell(backend, block, (at, mvs), search, &luma, &mut carries, (&mut sums, lane))? { unit }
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
            units.index_changes(backend, candidates, columns);
        }
        Ok(())
    };

    #[inline(never)]
    fn search_tip_units[T: ReconSample](
        backend: SimdBackend, sink: &CurrentFrameSurface<'_, T>, block: &CompoundMcBlock<'_, T>,
        candidates: &[[MotionVector; 2]], (cells, search): (&mut Vec<MotionCell>, &mut super::super::refinemv::TipSearchScratch),
        (columns, unit_size): (usize, usize), offset: ByteOffset,
    ) -> Result<()> => {
        let luma = LumaReference::pair(sink.info(), block, offset);
        for (row, row_cands) in candidates.chunks(columns).enumerate() {
            for (col, &mvs) in row_cands.iter().enumerate() {
                let at = [block.rect.luma_x + col * unit_size, block.rect.luma_y + row * unit_size].map(|v| v as i32);
                let out = super::super::refinemv::search_unit(backend, &luma, (at, [unit_size; 2]), (mvs, !block.refinemv_switchable), search)?.0;
                cells.push(MotionCell::from_refinemv(out));
            }
        }
        Ok(())
    };

    pub(crate) fn predict_tip_units[T: ReconSample](
        backend: SimdBackend, sink: &mut CurrentFrameSurface<'_, T>, block: &CompoundMcBlock<'_, T>,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_changes_matches_scalar_oracle() {
        let base_mv = [
            MotionVector { row: 16, col: -32 },
            MotionVector { row: -16, col: 48 },
        ];
        let base_cell = MotionCell::from_refinemv(base_mv);
        let oracle = |cells: &[MotionCell], cands: &[[MotionVector; 2]], cols: usize| -> Vec<u32> {
            let Some((&c0, &m0)) = cells.first().zip(cands.first()) else {
                return Vec::new();
            };
            if cols == 0
                || cols > 32
                || !fullpel_candidates(m0)
                || c0 != MotionCell::from_refinemv(m0)
            {
                return Vec::new();
            }
            let (mut out, mut total) = (Vec::new(), 0usize);
            for (r, k) in cells.chunks(cols).zip(cands.chunks(cols)) {
                let mask = r.iter().zip(k).enumerate().fold(0u32, |m, (i, (&a, &b))| {
                    m | (u32::from(a != c0 || b != m0) << i)
                });
                total += mask.count_ones() as usize;
                if total > cands.len() / 2 {
                    return Vec::new();
                }
                out.push(mask);
            }
            out
        };
        for backend in crate::test_support::test_backends() {
            for cols in [0usize, 1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 31, 32, 33] {
                let n = cols.max(1) * 3;
                for mode in 0u8..5 {
                    let mut cells = vec![base_cell; n];
                    let mut cands = vec![base_mv; n];
                    match mode {
                        0 => {}
                        1 if n > 1 => {
                            cells[1].mvs[1][1] += 1;
                            cells[n - 1].base_mvs[0].row += 1;
                            if n > 2 {
                                cands[n / 2][1].col -= 1;
                            }
                        }
                        2 => {
                            for i in (1..n).step_by(3) {
                                cells[i].mvs[0][0] ^= 1;
                            }
                        }
                        3 => {
                            for i in 1..n {
                                cands[i][0].row += 8;
                            }
                        }
                        _ => cands[0][0].row += 1,
                    }
                    let mut units = TipUnits {
                        cells: cells.clone(),
                        ..TipUnits::default()
                    };
                    units.index_changes(backend, &cands, cols);
                    assert_eq!(
                        units.row_changes(),
                        oracle(&cells, &cands, cols).as_slice(),
                        "cols={cols} mode={mode}"
                    );
                }
            }
        }
    }
}
