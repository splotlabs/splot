// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Non-TIP compound blocks with refine-MV and/or optical-flow cell grids.

use super::super::refinemv::{SEARCH_AREA, search_unit};
use super::*;
use crate::DecodeHeaderStateError;

mc_structs! {
    /// Refined cells and reusable scratch for a refined compound block.
    #[derive(Debug)]
    pub struct RefinedUnits {
        cells: Vec<MotionCell>, columns: usize, unit_size: usize, fullpel_runs: bool,
        optflow: OptflowScratch, initial: [Vec<u16>; 2],
        bytes: [[u8; SEARCH_AREA]; 2], samples: [[u16; SEARCH_AREA]; 2],
        program: Option<Box<GridProgram>>,
    }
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
    mc_fns! {
        pub(crate) fn temporal_mvs_at_luma_offset[S: Simd](&self, simd: S, x: usize, y: usize) -> splot_recon::Result<[MotionVector; 2]> => {
            let shift = self.unit_size.max(1).trailing_zeros();
            let col = x >> shift;
            let cells = self.cells.get((y >> shift) * self.columns + col..).unwrap_or_default();
            let first = cells.first().filter(|_| col < self.columns).ok_or(ReconError::ArithmeticOverflow { context: "refined motion lookup" })?;
            if self.unit_size != 4 { return Ok(stored_mvs(*first)); }
            let base = |c: &MotionCell| i32x4::load_array(simd, [c.base_mvs[0].row, c.base_mvs[0].col, c.base_mvs[1].row, c.base_mvs[1].col]);
            let mut sum = i32x4::splat(simd, 0);
            for row in cells.chunks(self.columns).take(2) {
                for c in row.iter().take((self.columns - col).min(2)) {
                    sum += i32x4::from_slice(simd, c.mvs.as_flattened()) - (base(c) << 1);
                }
            }
            let mv = base(first) + ((sum + (sum >> 31) + 4) >> 3);
            Ok([0, 2].map(|r| MotionVector { row: mv[r], col: mv[r + 1] }))
        };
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

mc_fns! {
    pub(crate) fn refine_block_units[T: ReconSample](backend: SimdBackend, sink: &CurrentFrameSurface<'_, T>, block: &CompoundMcBlock<'_, T>, units: &mut RefinedUnits, offset: ByteOffset) -> Result<()> => {
        let ((w, h), cands, bd) = ((block.rect.luma_w, block.rect.luma_h), block.mvs, sink.info().bit_depth());
        let luma = LumaReference::pair(sink.info(), block, offset);
        if luma.iter().any(|l| l.scaling().is_scaled()) || w == 0 || h == 0 {
            return Err(DecodeHeaderStateError::InvalidInterBlockModeState.into());
        }
        let RefinedUnits { cells, columns, unit_size, fullpel_runs, optflow, initial: [first, second], bytes, samples, .. } = units;
        if !block.use_refinemv {
            let Some(distances) = block.optflow_distances else { return Err(DecodeHeaderStateError::InvalidInterBlockModeState.into()); };
            let size = super::optflow_unit_size(w, h);
            let [p0, p1] = [first, second].map(|b| super::super::grown(b, w * h));
            let at = [block.rect.luma_x, block.rect.luma_y].map(|v| v as i32);
            for ((l, mv), p) in luma.iter().zip(cands).zip([&mut *p0, &mut *p1]) {
                initial_luma_prediction::<_, 0>(backend, l, (at, [w, h]), mv, None, p)?;
            }
            let deltas = splot_recon::derive_optflow_mv_deltas_into_with(backend, [&*p0, &*p1], [0; 2], w, [w, h], size, bd, distances, optflow)?;
            cells.clear();
            cells.extend(deltas.iter().map(|&d| MotionCell::from_optflow(cands, d)));
            (*columns, *unit_size) = (w / size, size);
            *fullpel_runs = fullpel_run_pairs(cells, *columns);
            return Ok(());
        }
        let (uw, uh) = (w.min(16), h.min(16));
        let (cw, ch) = if block.optflow_distances.is_some() { (8, 8) } else { (uw, uh) };
        (*columns, *unit_size) = (w / cw, if cw == 8 && ch == 8 { 8 } else { 16 });
        cells.clear();
        cells.resize(*columns * (h / ch), MotionCell::from_refinemv(cands));
        let [p0, p1] = [first, second].map(|b| super::super::grown(b, uw * uh));
        let allow_center = !block.refinemv_switchable;
        for y in (0..h).step_by(uh) {
            for x in (0..w).step_by(uw) {
                let (at, size) = ([block.rect.luma_x + x, block.rect.luma_y + y].map(|v| v as i32), [uw, uh]);
                let (mvs, searched) = if block.search_refinemv {
                    search_unit(backend, &luma, (at, size), (cands, allow_center), bytes, samples)?
                } else { (cands, false) };
                let Some(distances) = block.optflow_distances else {
                    if let Some(c) = cells.get_mut(y / uh * *columns + x / uw) { *c = MotionCell::from_refinemv(mvs); }
                    continue;
                };
                let stride = uw + 8;
                let offs = [(mvs[0].col - cands[0].col) / 8, (mvs[0].row - cands[0].row) / 8];
                let starts = [1, -1].map(|s| (4 + s * offs[1]) as usize * stride + (4 + s * offs[0]) as usize);
                macro_rules! deltas_of { ($p:expr, $st:expr, $str:expr) => { splot_recon::derive_optflow_mv_deltas_into_with(backend, $p, $st, $str, size, 8, bd, distances, optflow)? }; }
                let deltas = if !searched {
                    for (r, p) in [&mut *p0, &mut *p1].into_iter().enumerate() {
                        initial_luma_prediction::<_, 0>(backend, &luma[r], (at, size), mvs[r], Some((cands[r], size)), p)?;
                    }
                    deltas_of!([&*p0, &*p1], [0; 2], uw)
                } else if T::u8_slice(&[]).is_some() {
                    deltas_of!(bytes.each_ref().map(|a| &a[..]), starts, stride)
                } else {
                    deltas_of!(samples.each_ref().map(|a| &a[..]), starts, stride)
                };
                let ucols = uw / 8;
                for (i, &d) in deltas.iter().enumerate() {
                    if let Some(c) = cells.get_mut((y / 8 + i / ucols) * *columns + x / 8 + i % ucols) {
                        *c = MotionCell::from_optflow(mvs, d);
                    }
                }
            }
        }
        *fullpel_runs = fullpel_run_pairs(cells, *columns);
        Ok(())
    };

    pub(crate) fn predict_refined_block[T: ReconSample](backend: SimdBackend, sink: &mut CurrentFrameSurface<'_, T>, block: &CompoundMcBlock<'_, T>, units: &mut RefinedUnits, offset: ByteOffset) -> Result<()> => {
        let CompoundBlend::Average { implicit_mask, cwp_weight } = block.blend else {
            return Err(DecodeHeaderStateError::InvalidInterBlockModeState.into());
        };
        if block.warp_params.iter().any(Option::is_some) { return Err(DecodeHeaderStateError::InvalidInterBlockModeState.into()); }
        let (info, program) = (sink.info(), units.program.get_or_insert_default());
        let pass = MotionGridPass {
            changes: &[],
            backend, info, block, cells: &units.cells, candidates: &[], columns: units.columns,
            fullpel_runs: units.fullpel_runs, check_uniform: implicit_mask && cwp_weight == CWP_EQUAL, cwp_weight, offset,
        };
        let ((uw, uh), refine_only) = ((block.rect.luma_w.min(16), block.rect.luma_h.min(16)), block.optflow_distances.is_none());
        let luma_cell = if refine_only { (uw, uh) } else { (units.unit_size, units.unit_size) };
        let [_, (_, sx, sy), _] = super::super::mc_planes(info.pixel_format());
        let chroma = block.has_chroma.then(|| if refine_only { (uw >> sx, uh >> sy) } else { ((units.unit_size >> sx).max(4), (units.unit_size >> sy).max(4)) });
        pass.run_planes::<true, false>(sink, luma_cell, chroma, program)
    };
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn temporal_mvs_average_four_by_four_optflow_deltas_over_eight_by_eight() {
        let mv = |v| MotionVector {
            row: v,
            col: v * 5 + 2,
        };
        let cell = |q| MotionCell::from_optflow([mv(q), mv(-3 * q)], [[q, -3 * q], [4, q - 8]]);
        let cells = [1, 2, 3, 4].map(cell);
        let mut units = RefinedUnits {
            unit_size: 4,
            ..RefinedUnits::default()
        };
        for (columns, len, x, y, indices) in [
            (2, 4, 0, 0, &[0usize, 1, 2, 3][..]),
            (2, 3, 0, 0, &[0, 1, 2]),
            (1, 2, 0, 0, &[0, 1]),
            (2, 4, 4, 0, &[1, 3]),
            (2, 4, 0, 4, &[2, 3]),
            (2, 4, 4, 4, &[3]),
        ] {
            units.columns = columns;
            units.cells = cells[..len].to_vec();
            let expected = [0, 1].map(|r| {
                let (mut dy, mut dx) = (0, 0);
                for &i in indices {
                    let c = cells[i];
                    dy += c.mvs[r][0] - 2 * c.base_mvs[r].row;
                    dx += c.mvs[r][1] - 2 * c.base_mvs[r].col;
                }
                let base = cells[indices[0]].base_mvs[r];
                let round = |v| splot_recon::math::round2_signed_i32(v, 3);
                MotionVector {
                    row: base.row + round(dy),
                    col: base.col + round(dx),
                }
            });
            splot_core::with_simd!(crate::test_support::test_backend(), simd => {
                assert_eq!(units.temporal_mvs_at_luma_offset(simd, x, y), Ok(expected));
                assert!(units.temporal_mvs_at_luma_offset(simd, 4 * columns, y).is_err());
            });
        }
    }
}
