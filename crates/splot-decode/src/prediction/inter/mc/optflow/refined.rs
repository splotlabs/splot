// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Non-TIP compound blocks with refine-MV and/or optical-flow cell grids.

use super::super::refinemv::{SearchBuf, scratch_buf, search_unit};
use super::*;
use crate::DecodeHeaderStateError;

mc_structs! {
    /// Refined cells and reusable scratch for a refined compound block.
    #[derive(Debug, Default)]
    pub struct RefinedUnits {
        cells: Vec<MotionCell>, columns: usize, unit_size: usize, fullpel_runs: bool,
        optflow: OptflowScratch, initial: [Vec<u16>; 2], search_buf: SearchBuf,
        program: Option<Box<GridProgram>>,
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
        let RefinedUnits { cells, columns, unit_size, fullpel_runs, optflow, initial: [first, second], search_buf, .. } = units;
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
            cells.reserve(deltas.len());
            map_optflow_cells(backend, cands, deltas, |_, c| cells.push(c));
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
                    search_unit(backend, &luma, (at, size), (cands, allow_center), search_buf)?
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
                    deltas_of!(scratch_buf(&mut search_buf.bytes).each_ref().map(|a| &a[..]), starts, stride)
                } else {
                    deltas_of!(scratch_buf(&mut search_buf.samples).each_ref().map(|a| &a[..]), starts, stride)
                };
                let ucols = uw / 8;
                map_optflow_cells(backend, mvs, deltas, |i, c| {
                    if let Some(slot) = cells.get_mut((y / 8 + i / ucols) * *columns + x / 8 + i % ucols) { *slot = c; }
                });
            }
        }
        *fullpel_runs = fullpel_run_pairs(cells, *columns);
        Ok(())
    };
    fn map_optflow_cells(backend: SimdBackend, base_mvs: [MotionVector; 2], deltas: &[[[i32; 2]; 2]], mut emit: impl FnMut(usize, MotionCell)) => splot_core::with_simd!(backend, simd => splot_core::in_scope!(simd, {
        let b4 = i32x4::simd_from(simd, [base_mvs[0].row, base_mvs[0].col, base_mvs[1].row, base_mvs[1].col]) << 1;
        let (b8, lo8, hi8) = (simd.combine_i32x4(b4, b4), i32x8::splat(simd, -(1 << 17)), i32x8::splat(simd, (1 << 17) - 1));
        let mk = |v: i32x4<_>| { let [a, b, c, d] = v.to_array(); MotionCell { base_mvs, mvs: [[a, b], [c, d]] } };
        let (pairs, rem) = deltas.as_chunks::<2>();
        for (p, pair) in pairs.iter().enumerate() {
            let (c0, c1) = simd.split_i32x8((b8 + i32x8::from_slice(simd, pair.as_flattened().as_flattened())).max(lo8).min(hi8));
            emit(2 * p, mk(c0));
            emit(2 * p + 1, mk(c1));
        }
        if let Some(&d) = rem.first() {
            emit(2 * pairs.len(), mk((b4 + i32x4::from_slice(simd, d.as_flattened())).max(i32x4::splat(simd, -(1 << 17))).min(i32x4::splat(simd, (1 << 17) - 1))));
        }
    }));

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

    #[test]
    fn map_optflow_cells_matches_scalar_oracle() {
        let bases = [
            [MotionVector::ZERO; 2],
            [
                MotionVector {
                    row: 1 << 16,
                    col: -(1 << 16),
                },
                MotionVector {
                    row: -32768,
                    col: 32767,
                },
            ],
            [
                MotionVector {
                    row: -50000,
                    col: 40000,
                },
                MotionVector {
                    row: 65535,
                    col: -65535,
                },
            ],
        ];
        let vals = [
            0i32,
            1,
            -1,
            16,
            -16,
            1 << 17,
            -(1 << 17),
            1 << 18,
            -(1 << 18),
            i32::from(i16::MIN),
            i32::from(i16::MAX),
        ];
        let mut got = Vec::new();
        for backend in crate::test_support::test_backends() {
            for base in bases {
                for len in [0usize, 1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17] {
                    let deltas: Vec<[[i32; 2]; 2]> = (0..len)
                        .map(|i| {
                            [
                                [vals[i % vals.len()], vals[(i * 3 + 1) % vals.len()]],
                                [
                                    vals[(i * 5 + 2) % vals.len()],
                                    vals[(i * 7 + 3) % vals.len()],
                                ],
                            ]
                        })
                        .collect();
                    got.clear();
                    map_optflow_cells(backend, base, &deltas, |i, c| {
                        assert_eq!(i, got.len());
                        got.push(c);
                    });
                    let want: Vec<_> = deltas
                        .iter()
                        .map(|&d| MotionCell::from_optflow(base, d))
                        .collect();
                    assert_eq!(got, want, "len={len} base={base:?}");
                }
            }
        }
    }
}
