// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::headers::frame::{CcsoPlaneParams, FrameHeaderCore, ccso_quant_step};
pub use splot_recon::CCSO_OFFSET;
use splot_recon::{BitDepth, CCSO_LUT_LEN, CcsoRowConfig, CcsoUnitPlanes, PlaneId, ReconSample};

use super::cdef::{PlaneStrip, PlaneStripMut};
#[cfg(feature = "block-evidence")]
use crate::block_evidence::{BlockEvidenceState, CcsoEvidence};
#[cfg(not(feature = "block-evidence"))]
use splot_recon::ccso_filter_unit_with;
#[cfg(feature = "block-evidence")]
use splot_recon::{CcsoProbe, ccso_filter_unit_observed_with as ccso_filter_unit_with};

const MI_SIZE: usize = 4;
const CCSO_PLANES: usize = 3;

gen_structs! {
    /// Per-unit CCSO enable flags for all three planes.
    #[derive(Clone, Debug, Default, Eq, PartialEq)]
    pub struct CcsoUnitGrid {
        active: bool, shift: u32, plane_enabled: [bool; CCSO_PLANES],
        blocks: [Vec<u8>; CCSO_PLANES], grid_rows: usize, grid_cols: usize, row_offset: usize,
    }
    pub(crate) struct CcsoFrameConfig { planes: [Option<CcsoPlaneConfig>; CCSO_PLANES] }
    pub(crate) struct CcsoPlaneConfig {
        pub(crate) sub_y: usize, pub(crate) blk_w: usize, pub(crate) blk_h: usize,
        pub(crate) ccso_luma_log2: u32, pub(crate) bo_only: bool, pub(crate) row: CcsoRowConfig,
    }
}

impl CcsoUnitGrid {
    def_fns! {
        pub(crate) fn spare() -> Self => Self::default();
        pub(crate) fn take_blocks(&mut self) -> [Vec<u8>; CCSO_PLANES] => core::mem::take(&mut self.blocks);
        pub(crate) fn reset(&mut self, active: bool, shift: u32, plane_enabled: [bool; CCSO_PLANES], blocks: [Vec<u8>; CCSO_PLANES], grid_rows: usize, grid_cols: usize) -> Result<(), CcsoError> => {
            *self = Self::new(active, shift, plane_enabled, blocks, grid_rows, grid_cols)?;
            Ok(())
        };
        /// Builds a CCSO unit grid (enforcing `grid_rows * grid_cols == blocks[p].len()` when active).
        pub fn new(active: bool, shift: u32, plane_enabled: [bool; CCSO_PLANES], blocks: [Vec<u8>; CCSO_PLANES], grid_rows: usize, grid_cols: usize) -> Result<Self, CcsoError> => {
            if active {
                let cells = grid_rows.checked_mul(grid_cols).ok_or(CcsoError::Geometry)?;
                if blocks.iter().any(|plane| plane.len() != cells) { return Err(CcsoError::Geometry); }
            }
            Ok(Self { active, shift, plane_enabled, blocks, grid_rows, grid_cols, row_offset: 0 })
        };
        pub(crate) fn window_slice(&self, mi_row_start: usize, mi_row_end: usize) -> Self => {
            if !self.active || self.grid_rows == 0 || self.grid_cols == 0 { return self.clone(); }
            let step = 1usize.checked_shl(self.shift).unwrap_or(usize::MAX);
            let (e, s) = (mi_row_end.div_ceil(step).min(self.grid_rows), (mi_row_start / step).min(mi_row_end.div_ceil(step).min(self.grid_rows)));
            let blocks = core::array::from_fn(|p| if self.plane_enabled[p] { self.blocks[p].get(s * self.grid_cols..e * self.grid_cols).unwrap_or(&[]).to_vec() } else { Vec::new() });
            Self { active: self.active, shift: self.shift, plane_enabled: self.plane_enabled, blocks, grid_rows: e - s, grid_cols: self.grid_cols, row_offset: s }
        };
        const fn ccso_luma_size_log2(&self) -> u32 => self.shift + 2;
        pub(crate) const fn shift(&self) -> u32 => self.shift;
        pub(crate) const fn grid_rows(&self) -> usize => self.grid_rows;
        pub(crate) const fn grid_cols(&self) -> usize => self.grid_cols;
        pub fn plane_blocks(&self, plane: usize) -> Option<&[u8]> => self.blocks.get(plane).map(Vec::as_slice);
        pub(crate) fn write_tile_row(&mut self, plane: usize, row: usize, col_start: usize, src: &[u8]) => {
            if let Some(dst) = row.checked_sub(self.row_offset).and_then(|lr| self.blocks.get_mut(plane)?.get_mut(lr * self.grid_cols + col_start..lr * self.grid_cols + col_start + src.len())) { dst.copy_from_slice(src); }
        };
        pub(crate) fn load_plane_blocks(&mut self, plane: usize, src: &[u8]) -> Result<(), CcsoError> => {
            let dst = self.blocks.get_mut(plane).filter(|d| d.len() == src.len()).ok_or(CcsoError::Geometry)?;
            dst.copy_from_slice(src);
            Ok(())
        };
        fn block_value(&self, plane: usize, unit_row: usize, unit_col: usize) -> u8 => {
            let Some(lr) = unit_row.checked_sub(self.row_offset) else { return 0; };
            if lr >= self.grid_rows || unit_col >= self.grid_cols { return 0; }
            lr.checked_mul(self.grid_cols).and_then(|s| self.blocks.get(plane)?.get(s.checked_add(unit_col)?)).copied().unwrap_or(0)
        };
    }
}

impl CcsoFrameConfig {
    def_fns! { pub(crate) fn filters_plane(&self, plane: PlaneId) -> bool => self.planes.get(plane.index()).is_some_and(Option::is_some); }
}

def_fns! {
    pub(crate) fn prepare_ccso(core: &FrameHeaderCore, grid: &CcsoUnitGrid, bit_depth: BitDepth, subsampling: (usize, usize)) -> Result<CcsoFrameConfig, CcsoError> => {
        let mut planes = std::array::from_fn(|_| None);
        let Some(params) = core.ccso_params.as_ref().filter(|_| grid.active) else { return Ok(CcsoFrameConfig { planes }); };
        for (plane, prepared) in planes.iter_mut().enumerate() {
            if !grid.plane_enabled[plane] { continue; }
            let params = params.planes.get(plane).ok_or(CcsoError::Params)?;
            if params.ccso_planes { *prepared = Some(prepare_ccso_plane(plane, params, grid, bit_depth, subsampling)?); }
        }
        Ok(CcsoFrameConfig { planes })
    };
    fn prepare_ccso_plane(plane: usize, params: &CcsoPlaneParams, grid: &CcsoUnitGrid, bit_depth: BitDepth, subsampling: (usize, usize)) -> Result<CcsoPlaneConfig, CcsoError> => {
        let ((sub_x, sub_y), ccso_luma_log2) = (if plane == 0 { (0, 0) } else { subsampling }, grid.ccso_luma_size_log2());
        let blk = |sub: usize| 1usize.checked_shl(ccso_luma_log2.checked_sub(u32::try_from(sub).map_err(|_| CcsoError::Geometry)?).ok_or(CcsoError::Geometry)?).ok_or(CcsoError::Geometry);
        let (max_band_log2, ext_filter, bo_only, edge_clf, scale_idx, quant_idx) = (
            params.ccso_max_band_log2.ok_or(CcsoError::Params)?, params.ccso_ext_filter.ok_or(CcsoError::Params)?,
            params.ccso_bo_only.ok_or(CcsoError::Params)?, params.ccso_edge_clf.ok_or(CcsoError::Params)?,
            params.ccso_scale_idx.ok_or(CcsoError::Params)?, params.ccso_quant_idx.ok_or(CcsoError::Params)?,
        );
        let max_edge_interval = if bo_only { 1 } else { 3 - usize::from(edge_clf) };
        let max_band = 1usize.checked_shl(u32::from(max_band_log2)).ok_or(CcsoError::Geometry)?;
        let expected_offsets = max_edge_interval.checked_mul(max_edge_interval).and_then(|n| n.checked_mul(max_band)).ok_or(CcsoError::Geometry)?;
        if params.ccso_offset_idx.len() != expected_offsets { return Err(CcsoError::Params); }
        let band_shift = bit_depth.bits().checked_sub(max_band_log2).ok_or(CcsoError::Params)?;
        Ok(CcsoPlaneConfig {
            sub_y, blk_w: blk(sub_x)?, blk_h: blk(sub_y)?, ccso_luma_log2, bo_only,
            row: CcsoRowConfig {
                sub_x, edge_clf, quant_step: i32::from(ccso_quant_step(scale_idx, quant_idx)),
                max_edge_interval, max_band, sample_offsets: ccso_sample_offsets(ext_filter)?,
                max_sample: i32::from(bit_depth.max_sample()), band_shift,
                offset_lut: ccso_offset_lut(params)?, lut_blocks: expected_offsets.div_ceil(16),
            },
        })
    };
}

pub(crate) fn ccso_filter_strip<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    mut dst: [Option<PlaneStripMut<'_, T>>; CCSO_PLANES],
    deblocked_y: PlaneStrip<'_, T>,
    grid: &CcsoUnitGrid,
    config: &CcsoFrameConfig,
    lossless_grid: Option<&crate::filters::lossless::LosslessBlockGrid>,
    tile_starts: Option<(&[u32], &[u32])>,
    bru_modes: Option<&crate::filters::bru::BruModeMap>,
    lossless_saved: &mut Vec<T>,
    #[cfg(feature = "block-evidence")] capture: Option<(
        &BlockEvidenceState,
        PlaneId,
        splot_recon::PlaneRect,
    )>,
) -> Result<(), CcsoError> {
    for (plane, (prepared, destination)) in config.planes.iter().zip(dst.iter_mut()).enumerate() {
        if let Some(prepared) = prepared
            && let Some(destination) = destination.as_mut()
        {
            ccso_apply_plane(
                backend,
                destination,
                deblocked_y,
                plane,
                prepared,
                grid,
                lossless_grid,
                tile_starts,
                bru_modes,
                lossless_saved,
                #[cfg(feature = "block-evidence")]
                capture
                    .and_then(|(state, id, point)| (id.index() == plane).then_some((state, point))),
            )?;
        }
    }
    Ok(())
}

#[inline(never)]
fn ccso_apply_plane<D: ReconSample, L: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    destination: &mut PlaneStripMut<'_, D>,
    curr_luma: PlaneStrip<'_, L>,
    plane: usize,
    config: &CcsoPlaneConfig,
    grid: &CcsoUnitGrid,
    lossless_grid: Option<&crate::filters::lossless::LosslessBlockGrid>,
    tile_starts: Option<(&[u32], &[u32])>,
    bru_modes: Option<&crate::filters::bru::BruModeMap>,
    lossless_saved: &mut Vec<D>,
    #[cfg(feature = "block-evidence")] selected: Option<(
        &BlockEvidenceState,
        splot_recon::PlaneRect,
    )>,
) -> Result<(), CcsoError> {
    let destination_end_y = destination.end_y();
    if destination.width == 0
        || destination_end_y > destination.frame_height
        || curr_luma.width == 0
        || curr_luma.rows == 0
        || curr_luma.end_y() > curr_luma.frame_height
        || curr_luma.stride < curr_luma.width
        || curr_luma.row(curr_luma.origin_y).is_none()
        || curr_luma.row(curr_luma.end_y() - 1).is_none()
        || (D::MAX_VALUE == u16::from(u8::MAX) && config.row.max_sample != i32::from(u8::MAX))
    {
        return Err(CcsoError::Geometry);
    }
    let (plane_id, sub_x) = (
        [PlaneId::Y, PlaneId::U, PlaneId::V][plane.min(2)],
        config.row.sub_x,
    );
    let step =
        |blk: usize, sub: usize| bru_modes.map_or(blk, |m| blk.min((m.sb_samples() >> sub).max(1)));
    let ((step_h, step_w), width) = (
        (step(config.blk_h, config.sub_y), step(config.blk_w, sub_x)),
        destination.width,
    );
    let (first_unit_y, frame_max_luma_x, frame_max_luma_y) = (
        destination.origin_y / step_h * step_h,
        curr_luma.width - 1,
        curr_luma.frame_height.saturating_sub(1),
    );
    let (tile_rows, tile_cols) = tile_starts.map_or((None, None), |(r, c)| (Some(r), Some(c)));
    for y in (first_unit_y..destination_end_y).step_by(step_h) {
        let (mi_row, unit_row) = (
            (y << config.sub_y) / MI_SIZE,
            (y << config.sub_y) >> config.ccso_luma_log2,
        );
        let y_clamp = luma_tile_clamp(tile_rows, mi_row, frame_max_luma_y);
        let unit = |x: usize| {
            let mi_col = (x << sub_x) / MI_SIZE;
            let enabled = bru_modes.is_none_or(|m| m.active(mi_row, mi_col))
                && grid.block_value(plane, unit_row, (x << sub_x) >> config.ccso_luma_log2) != 0;
            (
                enabled,
                luma_tile_clamp(tile_cols, mi_col, frame_max_luma_x),
            )
        };
        let mut next = 0;
        while next < width {
            let (x, (enabled, clamp)) = (next, unit(next));
            next = x.saturating_add(step_w);
            if !enabled {
                #[cfg(feature = "block-evidence")]
                if let Some((state, point)) = selected
                    && (x..next).contains(&point.x())
                    && (destination.origin_y.max(y)
                        ..destination_end_y.min(y.saturating_add(step_h)))
                        .contains(&point.y())
                {
                    state.record_ccso(CcsoEvidence::UnitDisabled);
                }
                continue;
            }
            while next < width && unit(next) == (true, clamp) {
                next = next.saturating_add(step_w);
            }
            let (y_span, x_span) = (
                (
                    destination.origin_y.max(y),
                    destination_end_y.min(y.saturating_add(step_h)),
                ),
                (x, width.min(next)),
            );
            let mut lossless =
                |restore: bool, dst: &mut PlaneStripMut<'_, D>| -> Result<(), CcsoError> {
                    let Some(g) = lossless_grid else {
                        return Ok(());
                    };
                    if !restore {
                        lossless_saved.clear();
                    }
                    let mut at = 0;
                    for y3 in y_span.0..y_span.1 {
                        let row = dst.row_mut(y3).ok_or(CcsoError::Workspace)?;
                        copy_lossless_runs(
                            g,
                            plane_id,
                            (sub_x, config.sub_y),
                            y3,
                            x_span,
                            row,
                            lossless_saved,
                            &mut at,
                            restore,
                        )
                        .ok_or(CcsoError::Workspace)?;
                    }
                    Ok(())
                };
            lossless(false, destination)?;
            let mut planes = CcsoUnitPlanes {
                dst: destination.samples,
                dst_geom: (width, destination.stride, destination.origin_y),
                luma: curr_luma.samples,
                luma_geom: (
                    curr_luma.width,
                    curr_luma.stride,
                    curr_luma.origin_y,
                    curr_luma.rows,
                ),
            };
            #[cfg(feature = "block-evidence")]
            let mut probe = selected.and_then(|(state, point)| {
                let (px, py) = (point.x(), point.y());
                ((x_span.0..x_span.1).contains(&px) && (y_span.0..y_span.1).contains(&py))
                    .then(|| (state, CcsoProbe::new(px, py)))
            });
            if !ccso_filter_unit_with(
                backend,
                &mut planes,
                y_span,
                x_span,
                y_clamp,
                clamp,
                config.sub_y,
                config.bo_only,
                &config.row,
                #[cfg(feature = "block-evidence")]
                probe.as_mut().map(|(_, p)| p),
            ) {
                return Err(CcsoError::Geometry);
            }
            lossless(true, destination)?;
            #[cfg(feature = "block-evidence")]
            if let Some((state, probe)) = probe
                && let Some(sample) = probe.sample()
            {
                state.record_ccso(CcsoEvidence::Applied(sample));
            }
        }
    }
    Ok(())
}

def_fns! {
    pub(crate) fn copy_lossless_runs[D: ReconSample](grid: &crate::filters::lossless::LosslessBlockGrid, plane_id: PlaneId, (sub_x, sub_y): (usize, usize), y: usize, (x_start, x_end): (usize, usize), plane_row: &mut [D], saved: &mut Vec<D>, at: &mut usize, restore: bool) -> Option<()> => {
        let mut col = x_start;
        while col < x_end {
            let next = ((((col << sub_x) / MI_SIZE + 1) * MI_SIZE) >> sub_x).clamp(col + 1, x_end);
            if grid.plane_sample_lossless(plane_id, col, y, sub_x, sub_y) {
                let samples = plane_row.get_mut(col..next)?;
                if restore { samples.copy_from_slice(saved.get(*at..*at + samples.len())?); }
                else { saved.try_reserve(samples.len()).ok()?; saved.extend_from_slice(samples); }
                *at += samples.len();
            }
            col = next;
        }
        Some(())
    };
    fn ccso_offset_lut(params: &CcsoPlaneParams) -> Result<[u8; CCSO_LUT_LEN], CcsoError> => {
        let scale = i32::from(params.ccso_scale_idx.ok_or(CcsoError::Params)?) + 1;
        let mut lut = [0; CCSO_LUT_LEN];
        if params.ccso_offset_idx.len() > CCSO_LUT_LEN { return Err(CcsoError::Params); }
        for (byte, &offset_idx) in lut.iter_mut().zip(&params.ccso_offset_idx) {
            let base = CCSO_OFFSET.get(usize::from(offset_idx)).copied().ok_or(CcsoError::Params)?;
            *byte = i8::try_from(base * scale).map_err(|_| CcsoError::Params)? as u8;
        }
        Ok(lut)
    };
    pub(crate) fn luma_tile_clamp(starts: Option<&[u32]>, mi: usize, frame_max: usize) -> (usize, usize) => {
        if starts.is_none() { return (0, frame_max); }
        let (start_mi, end_mi) = super::cdef::tile_span(starts, mi, usize::MAX);
        let min = (start_mi * MI_SIZE).min(frame_max);
        (min, (end_mi * MI_SIZE).saturating_sub(1).min(frame_max).max(min))
    };
    pub fn ccso_sample_offsets(ext_filter: u8) -> Result<[(isize, isize); 2], CcsoError> => {
        const OFFSETS: [[(isize, isize); 2]; 7] = [
            [(0, -1), (0, 1)], [(-1, 0), (1, 0)], [(-1, -1), (1, 1)], [(1, -1), (-1, 1)],
            [(-2, -1), (2, 1)], [(-2, 1), (2, -1)], [(2, 0), (-2, 0)],
        ];
        OFFSETS.get(usize::from(ext_filter)).copied().ok_or(CcsoError::Params)
    };
}

#[derive(thiserror::Error)]
pub enum CcsoError {
    #[error("CCSO geometry is inconsistent")]
    Geometry,
    #[error("CCSO parameters are inconsistent")]
    Params,
    #[error("CCSO workspace access failed")]
    Workspace,
    #[error("CCSO lookup-table storage could not be reserved")]
    Allocation(PlaneId),
}

#[cfg(test)]
#[path = "ccso_tests.rs"]
mod tests;
