// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The 8x8 or 16x16 units of a § 7.13.3.2 TIP block: every unit's
//! refinement, then every plane predicted cell by cell straight into the
//! frame, with U and V sharing one pass of placements. A block of equal
//! full-pel units is predicted as one block.

use super::super::refinemv::{TipFullpelViews, fullpel_candidates};
use super::*;
use crate::DecodeHeaderStateError;

/// The refined units of one TIP block and the scratch that predicts them,
/// kept by the caller so that no block allocates or zeroes them.
#[derive(Debug, Default)]
pub struct TipUnits {
    pub(super) cells: Vec<MotionCell>,
    pub(super) fullpel_runs: bool,
    search: super::super::TipSearchScratch,
    program: Option<Box<GridProgram>>,
}

impl core::fmt::Debug for GridProgram {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("GridProgram")
    }
}

impl TipUnits {
    /// The § 5.20.4 stored motion vectors of unit `index`.
    pub(crate) fn stored_mvs(&self, index: usize) -> Option<[MotionVector; 2]> {
        self.cells.get(index).copied().map(stored_mvs)
    }
}

/// Refines the `unit_size` units of the TIP block `block` in raster order of
/// `columns` per row, each from its § 7.11.3 `candidates`: optical flow
/// (8x8 units only), else the § 7.13.3.3 refine-MV search when the block
/// searches, else the candidates.
pub(crate) fn refine_tip_units<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    sink: &CurrentFrameSurface<'_, '_, T>,
    block: &CompoundMcBlock<'_, T>,
    candidates: &[[MotionVector; 2]],
    units: &mut TipUnits,
    (columns, unit_size): (usize, usize),
    offset: ByteOffset,
) -> Result<()> {
    if candidates.is_empty() || columns == 0 {
        return Err(ReconError::ZeroDimension {
            field: "TIP compound motion grid",
        }
        .into());
    }
    let TipUnits {
        cells,
        fullpel_runs,
        search,
        ..
    } = units;
    cells.clear();
    cells
        .try_reserve(candidates.len())
        .map_err(|_| ReconError::ArithmeticOverflow {
            context: "TIP compound motion grid",
        })?;
    if block.optflow_distances.is_none() {
        search_tip_units(
            backend,
            sink,
            block,
            candidates,
            cells,
            search,
            (columns, unit_size),
            offset,
        )?;
        *fullpel_runs =
            candidates.iter().copied().any(fullpel_candidates) && fullpel_run_pairs(cells, columns);
        return Ok(());
    }
    let mut fullpel = false;
    let mut fullpel_views = None;
    let mut luma = LumaReference::pair(sink.info(), block, offset);
    let mut carries: [BilinearOverlapCarry<'_, T>; 2] = Default::default();
    for (row, candidates) in candidates.chunks(columns).enumerate() {
        for (col, &mvs) in candidates.iter().enumerate() {
            let rect = McBlockRect::from_luma_rect(
                block.rect.luma_x + col * 8,
                block.rect.luma_y + row * 8,
                8,
                8,
            );
            if fullpel_candidates(mvs) {
                fullpel = true;
                if let Some(views) = fullpel_views
                    .get_or_insert_with(|| TipFullpelViews::new(sink, block, (rect, mvs), offset))
                    && let Some(cell) = views.motion_cell(backend, sink, block, (rect, mvs))?
                {
                    cells.push(cell);
                    continue;
                }
            }
            let refined = super::super::refinemv::tip_refinemv_optflow_motion_cell(
                backend,
                block,
                (rect, mvs),
                search,
                &mut luma,
                &mut carries,
            )?;
            cells.push(match refined {
                Some(cell) => cell,
                None => tip_unit_motion_cell(backend, sink, block, (rect, mvs), &mut luma)?,
            });
        }
    }
    *fullpel_runs = fullpel && fullpel_run_pairs(cells, columns);
    Ok(())
}

/// The cells of units without optical flow: each unit's § 7.13.3.6 search
/// result when the block searches, else its candidates.
#[expect(clippy::too_many_arguments)]
#[inline(never)]
fn search_tip_units<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    sink: &CurrentFrameSurface<'_, '_, T>,
    block: &CompoundMcBlock<'_, T>,
    candidates: &[[MotionVector; 2]],
    cells: &mut Vec<MotionCell>,
    search: &mut super::super::refinemv::TipSearchScratch,
    (columns, unit_size): (usize, usize),
    offset: ByteOffset,
) -> Result<()> {
    let mut luma = LumaReference::pair(sink.info(), block, offset);
    for (index, &mvs) in candidates.iter().enumerate() {
        let rect = McBlockRect::from_luma_rect(
            block.rect.luma_x + index % columns * unit_size,
            block.rect.luma_y + index / columns * unit_size,
            unit_size,
            unit_size,
        );
        cells.push(MotionCell::from_refinemv(if block.search_refinemv {
            super::super::refinemv::search_unit(
                backend,
                &mut luma,
                (rect, mvs, !block.refinemv_switchable),
                &mut search.windows,
                &mut search.predictions,
            )?
            .0
        } else {
            mvs
        }));
    }
    Ok(())
}

/// Predicts every plane of the TIP block `block` from the units
/// [`refine_tip_units`] refined from `candidates`.
pub(crate) fn predict_tip_units<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    sink: &mut CurrentFrameSurface<'_, '_, T>,
    block: &CompoundMcBlock<'_, T>,
    candidates: &mut Vec<[MotionVector; 2]>,
    units: &mut TipUnits,
    (columns, unit_size): (usize, usize),
    offset: ByteOffset,
) -> Result<()> {
    let CompoundBlend::Average {
        implicit_mask,
        cwp_weight,
    } = block.blend
    else {
        return Err(DecodeHeaderStateError::InvalidInterTipPredictionState.into());
    };
    debug_assert!(block.warp_params.iter().all(Option::is_none));
    let info = sink.info();
    let pass = MotionGridPass {
        backend,
        info,
        block,
        cells: &units.cells,
        candidates,
        columns,
        fullpel_runs: units.fullpel_runs,
        check_uniform: implicit_mask && cwp_weight == CWP_EQUAL,
        cwp_weight,
        offset,
    };
    let program = units.program.get_or_insert_default();
    let [_, (_, sub_x, sub_y), _] = super::super::mc_planes(info.pixel_format());
    let chroma_cell = block
        .has_chroma
        .then_some((unit_size >> sub_x, unit_size >> sub_y));
    match unit_size {
        8 => pass.run_planes::<false, true>(sink, (8, 8), chroma_cell, program),
        16 => pass.run_planes::<true, true>(sink, (16, 16), chroma_cell, program),
        _ => Err(DecodeHeaderStateError::InvalidBlockGeometry.into()),
    }
}
