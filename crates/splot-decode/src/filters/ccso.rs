// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::headers::frame::{CcsoPlaneParams, FrameHeaderCore, ccso_quant_step};
pub use splot_recon::CCSO_OFFSET;
use splot_recon::{
    BitDepth, CCSO_LUT_LEN, CcsoRowConfig, PlaneId, ReconSample, ccso_filter_row_with,
};

use super::cdef::{PlaneStrip, PlaneStripMut};

const MI_SIZE: usize = 4;
const CCSO_PLANES: usize = 3;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CcsoUnitGrid {
    active: bool,
    shift: u32,
    plane_enabled: [bool; CCSO_PLANES],
    blocks: [Vec<u8>; CCSO_PLANES],
    grid_rows: usize,
    grid_cols: usize,
}

impl CcsoUnitGrid {
    pub(crate) fn spare() -> Self {
        Self {
            active: false,
            shift: 0,
            plane_enabled: [false; CCSO_PLANES],
            blocks: std::array::from_fn(|_| Vec::new()),
            grid_rows: 0,
            grid_cols: 0,
        }
    }

    pub(crate) fn take_blocks(&mut self) -> [Vec<u8>; CCSO_PLANES] {
        core::mem::take(&mut self.blocks)
    }

    pub(crate) fn reset(
        &mut self,
        active: bool,
        shift: u32,
        plane_enabled: [bool; CCSO_PLANES],
        blocks: [Vec<u8>; CCSO_PLANES],
        grid_rows: usize,
        grid_cols: usize,
    ) -> Result<(), CcsoError> {
        *self = Self::new(active, shift, plane_enabled, blocks, grid_rows, grid_cols)?;
        Ok(())
    }

    pub fn new(
        active: bool,
        shift: u32,
        plane_enabled: [bool; CCSO_PLANES],
        blocks: [Vec<u8>; CCSO_PLANES],
        grid_rows: usize,
        grid_cols: usize,
    ) -> Result<Self, CcsoError> {
        if active {
            let cells = grid_rows
                .checked_mul(grid_cols)
                .ok_or(CcsoError::Geometry)?;
            if blocks.iter().any(|plane| plane.len() != cells) {
                return Err(CcsoError::Geometry);
            }
        }
        Ok(Self {
            active,
            shift,
            plane_enabled,
            blocks,
            grid_rows,
            grid_cols,
        })
    }

    const fn ccso_luma_size_log2(&self) -> u32 {
        self.shift + 2
    }

    pub const fn shift(&self) -> u32 {
        self.shift
    }

    pub const fn grid_rows(&self) -> usize {
        self.grid_rows
    }

    pub const fn grid_cols(&self) -> usize {
        self.grid_cols
    }

    pub fn plane_blocks(&self, plane: usize) -> Option<&[u8]> {
        self.blocks.get(plane).map(Vec::as_slice)
    }

    fn block_value(&self, plane: usize, unit_row: usize, unit_col: usize) -> u8 {
        if unit_row >= self.grid_rows || unit_col >= self.grid_cols {
            return 0;
        }
        unit_row
            .checked_mul(self.grid_cols)
            .and_then(|start| start.checked_add(unit_col))
            .and_then(|index| self.blocks.get(plane).and_then(|grid| grid.get(index)))
            .copied()
            .unwrap_or(0)
    }
}

pub(crate) struct CcsoFrameConfig {
    planes: [Option<CcsoPlaneConfig>; CCSO_PLANES],
}

pub(crate) struct CcsoPlaneConfig {
    pub(crate) sub_y: usize,
    pub(crate) blk_w: usize,
    pub(crate) blk_h: usize,
    pub(crate) ccso_luma_log2: u32,
    pub(crate) bo_only: bool,
    pub(crate) row: CcsoRowConfig,
}

pub(crate) fn prepare_ccso(
    core: &FrameHeaderCore,
    grid: &CcsoUnitGrid,
    bit_depth: BitDepth,
    subsampling: (usize, usize),
) -> Result<CcsoFrameConfig, CcsoError> {
    let mut planes = std::array::from_fn(|_| None);
    let Some(params) = core.ccso_params.as_ref().filter(|_| grid.active) else {
        return Ok(CcsoFrameConfig { planes });
    };
    for (plane, prepared) in planes.iter_mut().enumerate() {
        if !grid.plane_enabled[plane] {
            continue;
        }
        let params = params.planes.get(plane).ok_or(CcsoError::Params)?;
        if params.ccso_planes {
            *prepared = Some(prepare_ccso_plane(
                plane,
                params,
                grid,
                bit_depth,
                subsampling,
            )?);
        }
    }
    Ok(CcsoFrameConfig { planes })
}

fn prepare_ccso_plane(
    plane: usize,
    params: &CcsoPlaneParams,
    grid: &CcsoUnitGrid,
    bit_depth: BitDepth,
    subsampling: (usize, usize),
) -> Result<CcsoPlaneConfig, CcsoError> {
    let (sub_x, sub_y) = if plane == 0 { (0, 0) } else { subsampling };
    let ccso_luma_log2 = grid.ccso_luma_size_log2();
    let shift_x = ccso_luma_log2
        .checked_sub(u32::try_from(sub_x).map_err(|_| CcsoError::Geometry)?)
        .ok_or(CcsoError::Geometry)?;
    let shift_y = ccso_luma_log2
        .checked_sub(u32::try_from(sub_y).map_err(|_| CcsoError::Geometry)?)
        .ok_or(CcsoError::Geometry)?;
    let max_band_log2 = params.ccso_max_band_log2.ok_or(CcsoError::Params)?;
    let ext_filter = params.ccso_ext_filter.ok_or(CcsoError::Params)?;
    let bo_only = params.ccso_bo_only.ok_or(CcsoError::Params)?;
    let edge_clf = params.ccso_edge_clf.ok_or(CcsoError::Params)?;
    let scale_idx = params.ccso_scale_idx.ok_or(CcsoError::Params)?;
    let quant_idx = params.ccso_quant_idx.ok_or(CcsoError::Params)?;
    let max_edge_interval: usize = if bo_only {
        1
    } else if edge_clf {
        2
    } else {
        3
    };
    let max_band = 1usize
        .checked_shl(u32::from(max_band_log2))
        .ok_or(CcsoError::Geometry)?;
    let expected_offsets = max_edge_interval
        .checked_mul(max_edge_interval)
        .and_then(|count| count.checked_mul(max_band))
        .ok_or(CcsoError::Geometry)?;
    if params.ccso_offset_idx.len() != expected_offsets {
        return Err(CcsoError::Params);
    }
    let band_shift = bit_depth
        .bits()
        .checked_sub(max_band_log2)
        .ok_or(CcsoError::Params)?;
    Ok(CcsoPlaneConfig {
        sub_y,
        blk_w: 1usize.checked_shl(shift_x).ok_or(CcsoError::Geometry)?,
        blk_h: 1usize.checked_shl(shift_y).ok_or(CcsoError::Geometry)?,
        ccso_luma_log2,
        bo_only,
        row: CcsoRowConfig {
            sub_x,
            edge_clf,
            quant_step: i32::from(ccso_quant_step(scale_idx, quant_idx)),
            max_edge_interval,
            max_band,
            sample_offsets: ccso_sample_offsets(ext_filter)?,
            max_sample: i32::from(bit_depth.max_sample()),
            band_shift,
            offset_lut: ccso_offset_lut(params)?,
            lut_blocks: expected_offsets.div_ceil(16),
        },
    })
}

impl CcsoFrameConfig {
    pub(crate) fn filters_plane(&self, plane: PlaneId) -> bool {
        self.planes.get(plane.index()).is_some_and(Option::is_some)
    }
}

#[expect(clippy::too_many_arguments)]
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
) -> Result<(), CcsoError> {
    for (plane, (prepared, destination)) in config.planes.iter().zip(dst.iter_mut()).enumerate() {
        let Some(prepared) = prepared else {
            continue;
        };
        let Some(destination) = destination.as_mut() else {
            continue;
        };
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
        )?;
    }
    Ok(())
}

#[expect(clippy::too_many_arguments)]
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

    let plane_id = plane_id(plane);
    let sub_x = config.row.sub_x;
    let step_h = bru_modes.map_or(config.blk_h, |modes| {
        config
            .blk_h
            .min((modes.sb_samples() >> config.sub_y).max(1))
    });
    let step_w = bru_modes.map_or(config.blk_w, |modes| {
        config.blk_w.min((modes.sb_samples() >> sub_x).max(1))
    });
    let first_unit_y = destination.origin_y / step_h * step_h;
    let frame_max_luma_x = curr_luma.width - 1;
    let frame_max_luma_y = curr_luma.frame_height.saturating_sub(1);
    let (tile_rows, tile_cols) = match tile_starts {
        Some((rows, cols)) => (Some(rows), Some(cols)),
        None => (None, None),
    };
    let width = destination.width;
    if lossless_grid.is_some() && lossless_saved.capacity() < width {
        lossless_saved
            .try_reserve_exact(width - lossless_saved.len())
            .map_err(|_| CcsoError::Allocation(plane_id))?;
    }
    for y in (first_unit_y..destination_end_y).step_by(step_h) {
        let mi_row = (y << config.sub_y) / MI_SIZE;
        let (min_luma_y, max_luma_y) = luma_tile_clamp(tile_rows, mi_row, frame_max_luma_y);
        let unit_row = (y << config.sub_y) >> config.ccso_luma_log2;
        let unit = |x: usize| {
            let mi_col = (x << sub_x) / MI_SIZE;
            let bru_active = bru_modes.is_none_or(|modes| modes.active(mi_row, mi_col));
            let enabled = bru_active
                && grid.block_value(plane, unit_row, (x << sub_x) >> config.ccso_luma_log2) != 0;
            (
                enabled,
                luma_tile_clamp(tile_cols, mi_col, frame_max_luma_x),
            )
        };
        let mut next = 0;
        while next < width {
            let x = next;
            let (enabled, clamp) = unit(x);
            next = x.saturating_add(step_w);
            if !enabled {
                continue;
            }
            while next < width && unit(next) == (true, clamp) {
                next = next.saturating_add(step_w);
            }
            let y_start = destination.origin_y.max(y);
            let y_end = destination_end_y.min(y.saturating_add(step_h));
            let x_end = width.min(next);
            for y3 in y_start..y_end {
                let y_luma = y3 << config.sub_y;
                let center_row =
                    clamped_luma_row(curr_luma, y_luma as isize, min_luma_y, max_luma_y)?;
                let offset_rows = if config.bo_only {
                    None
                } else {
                    Some((
                        clamped_luma_row(
                            curr_luma,
                            y_luma as isize + config.row.sample_offsets[0].1,
                            min_luma_y,
                            max_luma_y,
                        )?,
                        clamped_luma_row(
                            curr_luma,
                            y_luma as isize + config.row.sample_offsets[1].1,
                            min_luma_y,
                            max_luma_y,
                        )?,
                    ))
                };
                let plane_row = destination.row_mut(y3).ok_or(CcsoError::Workspace)?;
                if let Some(lgrid) = lossless_grid {
                    lossless_saved.clear();
                    copy_lossless_runs(
                        lgrid,
                        plane_id,
                        (sub_x, config.sub_y),
                        y3,
                        (x, x_end),
                        plane_row,
                        lossless_saved,
                        false,
                    )
                    .ok_or(CcsoError::Workspace)?;
                }
                if !ccso_filter_row_with(
                    backend,
                    plane_row,
                    center_row,
                    offset_rows,
                    (x, x_end),
                    clamp,
                    &config.row,
                ) {
                    return Err(CcsoError::Geometry);
                }
                if let Some(lgrid) = lossless_grid {
                    copy_lossless_runs(
                        lgrid,
                        plane_id,
                        (sub_x, config.sub_y),
                        y3,
                        (x, x_end),
                        plane_row,
                        lossless_saved,
                        true,
                    )
                    .ok_or(CcsoError::Workspace)?;
                }
            }
        }
    }
    Ok(())
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn copy_lossless_runs<D: ReconSample>(
    grid: &crate::filters::lossless::LosslessBlockGrid,
    plane_id: PlaneId,
    (sub_x, sub_y): (usize, usize),
    y: usize,
    (x_start, x_end): (usize, usize),
    plane_row: &mut [D],
    saved: &mut Vec<D>,
    restore: bool,
) -> Option<()> {
    let (mut col, mut at) = (x_start, 0);
    while col < x_end {
        let next = ((((col << sub_x) / MI_SIZE + 1) * MI_SIZE) >> sub_x).clamp(col + 1, x_end);
        if grid.plane_sample_lossless(plane_id, col, y, sub_x, sub_y) {
            let samples = plane_row.get_mut(col..next)?;
            if restore {
                samples.copy_from_slice(saved.get(at..at + samples.len())?);
            } else {
                saved.extend_from_slice(samples);
            }
            at += samples.len();
        }
        col = next;
    }
    Some(())
}

fn ccso_offset_lut(params: &CcsoPlaneParams) -> Result<[u8; CCSO_LUT_LEN], CcsoError> {
    let scale = i32::from(params.ccso_scale_idx.ok_or(CcsoError::Params)?) + 1;
    let mut lut = [0; CCSO_LUT_LEN];
    if params.ccso_offset_idx.len() > CCSO_LUT_LEN {
        return Err(CcsoError::Params);
    }
    for (byte, &offset_idx) in lut.iter_mut().zip(&params.ccso_offset_idx) {
        let base = CCSO_OFFSET
            .get(usize::from(offset_idx))
            .copied()
            .ok_or(CcsoError::Params)?;
        *byte = i8::try_from(base * scale).map_err(|_| CcsoError::Params)? as u8;
    }
    Ok(lut)
}

fn clamped_luma_row<T: ReconSample>(
    curr_luma: PlaneStrip<'_, T>,
    y: isize,
    min_y: usize,
    max_y: usize,
) -> Result<&'_ [T], CcsoError> {
    curr_luma
        .row(y.clamp(min_y as isize, max_y as isize) as usize)
        .ok_or(CcsoError::Geometry)
}

pub(crate) fn luma_tile_clamp(
    starts: Option<&[u32]>,
    mi: usize,
    frame_max: usize,
) -> (usize, usize) {
    let (start_mi, end_mi) = super::cdef::tile_span(starts, mi, usize::MAX);
    if starts.is_none() {
        return (0, frame_max);
    }
    let min = (start_mi * MI_SIZE).min(frame_max);
    let max = (end_mi * MI_SIZE).saturating_sub(1).min(frame_max);
    (min, max.max(min))
}

pub fn ccso_sample_offsets(ext_filter: u8) -> Result<[(isize, isize); 2], CcsoError> {
    match ext_filter {
        0 => Ok([(0, -1), (0, 1)]),
        1 => Ok([(-1, 0), (1, 0)]),
        2 => Ok([(-1, -1), (1, 1)]),
        3 => Ok([(1, -1), (-1, 1)]),
        4 => Ok([(-2, -1), (2, 1)]),
        5 => Ok([(-2, 1), (2, -1)]),
        6 => Ok([(2, 0), (-2, 0)]),
        _ => Err(CcsoError::Params),
    }
}

const fn plane_id(plane: usize) -> PlaneId {
    match plane {
        0 => PlaneId::Y,
        1 => PlaneId::U,
        _ => PlaneId::V,
    }
}

#[derive(Debug, thiserror::Error)]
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
