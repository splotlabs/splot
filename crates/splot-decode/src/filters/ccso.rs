// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use fearless_simd::{Simd, i8x32, i16x16, prelude::*, u8x16, u8x32, u16x16};

use splot_core::headers::frame::{CcsoPlaneParams, FrameHeaderCore, ccso_quant_step};
use splot_recon::{BitDepth, PlaneId, ReconSample};

const MI_SIZE: usize = 4;
#[cfg(test)]
use super::source::{StripeCopyError, StripeInitialization::CopyAll};
#[cfg(test)]
use splot_recon::{CurrentFrameWorkspace, PlaneRect};

use super::{
    cdef::CdefFrame,
    source::{FramePlane, StripePlane},
};

const CCSO_PLANES: usize = 3;
pub const CCSO_OFFSET: [i32; 8] = [0, 1, -1, 3, -3, 7, -7, -10];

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
        if !active {
            return Ok(Self {
                active,
                shift,
                plane_enabled,
                blocks,
                grid_rows,
                grid_cols,
            });
        }
        let cells = grid_rows
            .checked_mul(grid_cols)
            .ok_or(CcsoError::Geometry)?;
        if blocks.iter().any(|plane| plane.len() != cells) {
            return Err(CcsoError::Geometry);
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

    const fn active(&self) -> bool {
        self.active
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

struct CcsoPlaneConfig {
    sub_x: usize,
    sub_y: usize,
    blk_w: usize,
    blk_h: usize,
    ccso_luma_log2: u32,
    bo_only: bool,
    edge_clf: bool,
    quant_step: i32,
    max_edge_interval: usize,
    max_band: usize,
    sample_offsets: [(isize, isize); 2],
    max_sample: i32,
    band_shift: u8,
    offset_lut: [u8; CCSO_LUT_LEN],
    lut_blocks: usize,
}

const CCSO_LUT_LEN: usize = 80;

pub(crate) fn prepare_ccso(
    core: &FrameHeaderCore,
    grid: &CcsoUnitGrid,
    bit_depth: BitDepth,
    subsampling: (usize, usize),
) -> Result<CcsoFrameConfig, CcsoError> {
    let mut planes = std::array::from_fn(|_| None);
    if !grid.active() {
        return Ok(CcsoFrameConfig { planes });
    }
    let Some(params) = core.ccso_params.as_ref() else {
        return Ok(CcsoFrameConfig { planes });
    };
    for (plane, prepared) in planes.iter_mut().enumerate() {
        if !grid.plane_enabled[plane] {
            continue;
        }
        let params = params.planes.get(plane).ok_or(CcsoError::Params)?;
        if !params.ccso_planes {
            continue;
        }
        *prepared = Some(prepare_ccso_plane(
            plane,
            params,
            grid,
            bit_depth,
            subsampling,
        )?);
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
    let (sub_x, sub_y) = if plane_id(plane) == PlaneId::Y {
        (0, 0)
    } else {
        subsampling
    };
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
    let max_edge_interval = if bo_only {
        1usize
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
        sub_x,
        sub_y,
        blk_w: 1usize.checked_shl(shift_x).ok_or(CcsoError::Geometry)?,
        blk_h: 1usize.checked_shl(shift_y).ok_or(CcsoError::Geometry)?,
        ccso_luma_log2,
        bo_only,
        edge_clf,
        quant_step: i32::from(ccso_quant_step(scale_idx, quant_idx)),
        max_edge_interval,
        max_band,
        sample_offsets: ccso_sample_offsets(ext_filter)?,
        max_sample: i32::from(bit_depth.max_sample()),
        band_shift,
        offset_lut: ccso_offset_lut(params)?,
        lut_blocks: expected_offsets.div_ceil(16),
    })
}

impl CcsoFrameConfig {
    pub(crate) fn filters_plane(&self, plane: PlaneId) -> bool {
        self.planes.get(plane.index()).is_some_and(Option::is_some)
    }
}

pub(crate) fn ccso_stripe<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    frame: &mut CdefFrame<'_, T>,
    grid: &CcsoUnitGrid,
    config: &CcsoFrameConfig,
    lossless_grid: Option<&crate::filters::lossless::LosslessBlockGrid>,
    tile_starts: Option<(&[u32], &[u32])>,
    bru_modes: Option<&crate::filters::bru::BruModeMap>,
) -> Result<(), CcsoError> {
    let luma = frame.deblocked_y;
    let destinations = [
        Some(&mut frame.filtered_y),
        frame.filtered_u.as_mut(),
        frame.filtered_v.as_mut(),
    ];
    for (plane, (prepared, destination)) in config.planes.iter().zip(destinations).enumerate() {
        let Some(prepared) = prepared else {
            continue;
        };
        let destination = destination.ok_or(CcsoError::Workspace)?;
        ccso_apply(
            backend,
            destination,
            luma,
            plane,
            prepared,
            grid,
            lossless_grid,
            tile_starts,
            bru_modes,
        )?;
    }
    Ok(())
}

#[expect(clippy::too_many_arguments)]
#[cfg(test)]
fn ccso_plane<T: ReconSample>(
    workspace: &mut CurrentFrameWorkspace<T>,
    curr_luma: &[u16],
    luma_width: usize,
    luma_height: usize,
    plane: usize,
    params: &CcsoPlaneParams,
    grid: &CcsoUnitGrid,
    lossless_grid: Option<&crate::filters::lossless::LosslessBlockGrid>,
    bit_depth: BitDepth,
) -> Result<(), CcsoError> {
    let plane_id = plane_id(plane);
    let pixel_format = workspace.info().pixel_format();
    let subsampling = (
        usize::from(pixel_format.subsampling_x()),
        usize::from(pixel_format.subsampling_y()),
    );
    let prepared = prepare_ccso_plane(plane, params, grid, bit_depth, subsampling)?;
    let source = FramePlane::new(workspace, plane_id).ok_or(CcsoError::Workspace)?;
    let width = source.width();
    let height = source.frame_height();
    let mut filtered = StripePlane::copy_from_into(source, 0, height, None, CopyAll).map_err(
        |error| match error {
            StripeCopyError::Allocation(plane) => CcsoError::Allocation(plane),
            StripeCopyError::Geometry => CcsoError::Workspace,
        },
    )?;
    crate::test_support::with_auto_backend!(backend => {
        ccso_apply(
            backend,
            &mut filtered,
            FramePlane::window(curr_luma, luma_width, luma_height, 0, luma_height)
                .ok_or(CcsoError::Workspace)?,
            plane,
            &prepared,
            grid,
            lossless_grid,
            None,
            None,
        )?;
        workspace
            .write_rect_with(
                backend,
                plane_id,
                PlaneRect::new(0, 0, width, height).map_err(|_| CcsoError::Geometry)?,
                filtered.samples(),
                filtered.stride(),
            )
            .map_err(|_| CcsoError::Workspace)
    })
}

#[expect(clippy::too_many_arguments)]
fn ccso_apply<D: ReconSample, L: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    destination: &mut StripePlane<D>,
    curr_luma: FramePlane<'_, L>,
    plane: usize,
    config: &CcsoPlaneConfig,
    grid: &CcsoUnitGrid,
    lossless_grid: Option<&crate::filters::lossless::LosslessBlockGrid>,
    tile_starts: Option<(&[u32], &[u32])>,
    bru_modes: Option<&crate::filters::bru::BruModeMap>,
) -> Result<(), CcsoError> {
    let destination_end_y = destination.end_y().ok_or(CcsoError::Geometry)?;
    if destination.width() == 0
        || destination_end_y > destination.frame_height()
        || curr_luma.width() == 0
        || curr_luma.end_y() > curr_luma.frame_height()
        || curr_luma.stride() < curr_luma.width()
        || curr_luma.row(curr_luma.origin_y()).is_none()
        || curr_luma.row(curr_luma.end_y() - 1).is_none()
        || (D::MAX_VALUE == u16::from(u8::MAX) && config.max_sample != i32::from(u8::MAX))
    {
        return Err(CcsoError::Geometry);
    }

    let plane_id = plane_id(plane);
    let step_h = bru_modes.map_or(config.blk_h, |modes| {
        config
            .blk_h
            .min((modes.sb_samples() >> config.sub_y).max(1))
    });
    let step_w = bru_modes.map_or(config.blk_w, |modes| {
        config
            .blk_w
            .min((modes.sb_samples() >> config.sub_x).max(1))
    });
    let first_unit_y = destination.origin_y() / step_h * step_h;
    let frame_max_luma_x = curr_luma.width() - 1;
    let frame_max_luma_y = curr_luma.frame_height().saturating_sub(1);
    let (tile_rows, tile_cols) = match tile_starts {
        Some((rows, cols)) => (Some(rows), Some(cols)),
        None => (None, None),
    };
    let width = destination.width();
    let mut lossless_saved = Vec::new();
    if lossless_grid.is_some() {
        lossless_saved
            .try_reserve_exact(width)
            .map_err(|_| CcsoError::Allocation(plane_id))?;
    }
    for y in (first_unit_y..destination_end_y).step_by(step_h) {
        let mi_row = (y << config.sub_y) / MI_SIZE;
        let (min_luma_y, max_luma_y) = luma_tile_clamp(tile_rows, mi_row, frame_max_luma_y);
        let unit_row = (y << config.sub_y) >> config.ccso_luma_log2;
        let unit = |x: usize| {
            let mi_col = (x << config.sub_x) / MI_SIZE;
            let bru_active = bru_modes.is_none_or(|modes| modes.active(mi_row, mi_col));
            let enabled = bru_active
                && grid.block_value(
                    plane,
                    unit_row,
                    (x << config.sub_x) >> config.ccso_luma_log2,
                ) != 0;
            let clamp = luma_tile_clamp(tile_cols, mi_col, frame_max_luma_x);
            (enabled, clamp)
        };
        let mut next = 0;
        while next < width {
            let x = next;
            let (enabled, (min_luma_x, max_luma_x)) = unit(x);
            next = x.saturating_add(step_w);
            if !enabled {
                continue;
            }
            while next < width && unit(next) == (true, (min_luma_x, max_luma_x)) {
                next = next.saturating_add(step_w);
            }
            let y_start = destination.origin_y().max(y);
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
                            y_luma as isize + config.sample_offsets[0].1,
                            min_luma_y,
                            max_luma_y,
                        )?,
                        clamped_luma_row(
                            curr_luma,
                            y_luma as isize + config.sample_offsets[1].1,
                            min_luma_y,
                            max_luma_y,
                        )?,
                    ))
                };
                let plane_row = destination.row_mut(y3).ok_or(CcsoError::Workspace)?;
                let lossless_runs = |plane_row: &mut [D], restore: bool, saved: &mut Vec<D>| {
                    let Some(grid) = lossless_grid else {
                        return Some(());
                    };
                    let (mut column, mut at) = (x, 0);
                    while column < x_end {
                        let next = ((((column << config.sub_x) / MI_SIZE + 1) * MI_SIZE)
                            >> config.sub_x)
                            .clamp(column + 1, x_end);
                        if grid.plane_sample_lossless(
                            plane_id,
                            column,
                            y3,
                            config.sub_x,
                            config.sub_y,
                        ) {
                            let samples = plane_row.get_mut(column..next)?;
                            if restore {
                                samples.copy_from_slice(saved.get(at..at + samples.len())?);
                            } else {
                                saved.extend_from_slice(samples);
                            }
                            at += samples.len();
                        }
                        column = next;
                    }
                    Some(())
                };
                if lossless_grid.is_some() {
                    lossless_saved.clear();
                    lossless_runs(plane_row, false, &mut lossless_saved)
                        .ok_or(CcsoError::Workspace)?;
                }
                let clamp = (min_luma_x, max_luma_x);
                ccso_simd_row(
                    backend,
                    plane_row,
                    center_row,
                    offset_rows,
                    x,
                    x_end,
                    clamp,
                    config,
                )
                .ok_or(CcsoError::Geometry)?;
                if lossless_grid.is_some() {
                    lossless_runs(plane_row, true, &mut lossless_saved)
                        .ok_or(CcsoError::Workspace)?;
                }
            }
        }
    }
    Ok(())
}

const CCSO_LANES: usize = 16;
const GROUP: usize = 2 * CCSO_LANES;

/// Borrows a complete luma span or replicates the nearest sample at each tile edge.
fn ccso_taps<'a, L: ReconSample>(
    row: &'a [L],
    start: isize,
    (min, max): (usize, usize),
    staged: &'a mut [L],
) -> Option<&'a [L]> {
    if start >= min as isize && start + staged.len() as isize <= max as isize + 1 {
        return row.get(start as usize..start as usize + staged.len());
    }
    let left = (min as isize - start).clamp(0, staged.len() as isize) as usize;
    let first = (start.max(min as isize) as usize).min(max + 1);
    let len = (max + 1 - first).min(staged.len() - left);
    let inside = row.get(first..first + len)?;
    staged[..left].fill(*row.get(min)?);
    staged[left..left + len].copy_from_slice(inside); // splot-copy-ok: one clipped CCSO group
    staged[left + len..].fill(*row.get(max)?);
    Some(staged)
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn ccso_luma<S: Simd, V: SimdBase<S>, const SUB_X: usize>(
    simd: S,
    row: &[V::Element],
) -> Option<V> {
    let low = V::from_slice(simd, row.get(..V::LEN)?);
    if SUB_X == 0 {
        return Some(low);
    }
    Some(low.unzip_low(V::from_slice(simd, row.get(V::LEN..2 * V::LEN)?)))
}

#[expect(clippy::too_many_arguments)]
fn ccso_simd_row<D: ReconSample, L: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    destination: &mut [D],
    center_row: &[L],
    offset_rows: Option<(&[L], &[L])>,
    x_start: usize,
    x_end: usize,
    tile_clamp: (usize, usize),
    config: &CcsoPlaneConfig,
) -> Option<()> {
    let args = (destination, center_row, offset_rows, x_start, x_end);
    splot_core::with_simd!(backend, simd => match config.sub_x {
        0 => ccso_lanes_span::<_, D, L, 0>(simd, args, tile_clamp, config),
        1 => ccso_lanes_span::<_, D, L, 1>(simd, args, tile_clamp, config),
        _ => None,
    })
}

type CcsoRowArgs<'a, D, L> = (
    &'a mut [D],
    &'a [L],
    Option<(&'a [L], &'a [L])>,
    usize,
    usize,
);

#[expect(clippy::inline_always)]
#[inline(always)]
fn ccso_lanes_span<S: Simd, D: ReconSample, L: ReconSample, const SUB_X: usize>(
    simd: S,
    (destination, center_row, offset_rows, x_start, x_end): CcsoRowArgs<'_, D, L>,
    tile_clamp: (usize, usize),
    config: &CcsoPlaneConfig,
) -> Option<()> {
    splot_core::in_scope!(simd, {
        let [dx0, dx1] = if offset_rows.is_some() {
            config.sample_offsets.map(|(dx, _)| dx)
        } else {
            [0; 2]
        };
        let (row0, row1) = offset_rows.unwrap_or((center_row, center_row));
        let step = CCSO_LANES << SUB_X;
        let blocks = config.lut_blocks;
        let (class_weight0, class_weight1) =
            (config.max_edge_interval * config.max_band, config.max_band);
        macro_rules! edge_offset {
            ($vec:ident, $elem:ty, $r0:expr, $r1:expr, $centers:expr, $q:expr) => {{
                let (r0, r1, centers, q, zero) = ($r0, $r1, $centers, $q, $vec::splat(simd, 0));
                let (w0, w1) = (
                    $vec::splat(simd, class_weight0 as $elem),
                    $vec::splat(simd, class_weight1 as $elem),
                );
                let mut offset = r0.saturating_add(q).simd_ge(centers).select(w0, zero)
                    + r1.saturating_add(q).simd_ge(centers).select(w1, zero);
                if !config.edge_clf {
                    let threshold = centers.saturating_add(q);
                    offset += r0.simd_gt(threshold).select(w0, zero)
                        + r1.simd_gt(threshold).select(w1, zero);
                }
                offset
            }};
        }
        let quant_step_u16 = u16x16::splat(simd, config.quant_step as u16);
        let index_u16 = {
            #[inline(always)]
            |rows: [&[L]; 3]| -> Option<u8x16<S>> {
                let [center, row0, row1] = rows;
                let load = {
                    #[inline(always)]
                    |row| ccso_luma::<S, u16x16<S>, SUB_X>(simd, L::u16_slice(row)?)
                };
                let centers = load(center)?;
                let mut index = centers >> u32::from(config.band_shift);
                if offset_rows.is_some() {
                    index += edge_offset!(
                        u16x16,
                        u16,
                        load(row0)?,
                        load(row1)?,
                        centers,
                        quant_step_u16
                    );
                }
                let (low, high) = simd.split_u16x16(index);
                Some(simd.narrow_u16x8(low, high))
            }
        };
        let max_sample = i16x16::splat(simd, config.max_sample as i16);
        let quant_step = u8x32::splat(simd, config.quant_step.clamp(0, 255) as u8);
        let band_shift = u32::from(config.band_shift.min(8));
        let band_mask = u8x32::splat(simd, (0xffu16 >> band_shift) as u8);
        let bias = u8x32::splat(simd, 0x80);
        let luma = {
            #[inline(always)]
            |row: &[L]| ccso_luma::<S, u8x32<S>, SUB_X>(simd, L::u8_slice(row)?)
        };
        let wide_index = {
            #[inline(always)]
            |centers: &[L], taps0: &[L], taps1: &[L]| -> Option<u8x32<S>> {
                if L::u8_slice(centers).is_none() {
                    let half = {
                        #[inline(always)]
                        |at: usize| {
                            index_u16([centers.get(at..)?, taps0.get(at..)?, taps1.get(at..)?])
                        }
                    };
                    return Some(simd.combine_u8x16(half(0)?, half(step)?));
                }
                let centers = luma(centers)?;
                let mut index = (centers.bitcast::<u16x16<S>>() >> band_shift)
                    .bitcast::<u8x32<S>>()
                    & band_mask;
                if offset_rows.is_some() {
                    let (row0, row1) = (luma(taps0)?, luma(taps1)?);
                    index += edge_offset!(u8x32, u8, row0, row1, centers, quant_step);
                }
                Some(index)
            }
        };
        let add = {
            #[inline(always)]
            |offset: u8x32<S>, output: &mut [D; GROUP]| {
                let offset = offset.bitcast::<i8x32<S>>();
                if let Some(bytes) = D::u8_slice_mut(output) {
                    let samples = (u8x32::from_slice(simd, bytes) ^ bias).bitcast::<i8x32<S>>();
                    (samples.saturating_add(offset).bitcast::<u8x32<S>>() ^ bias)
                        .store_slice(bytes);
                    return Some(());
                }
                let (low, high) = simd.widen_i8x32(offset);
                let words = D::u16_slice_mut(output)?;
                for (output, offset) in words
                    .as_chunks_mut::<CCSO_LANES>()
                    .0
                    .iter_mut()
                    .zip([low, high])
                {
                    let lanes = u16x16::from_slice(simd, output);
                    let lanes = (lanes.bitcast::<i16x16<S>>() + offset)
                        .max(i16x16::splat(simd, 0))
                        .min(max_sample);
                    lanes.bitcast::<u16x16<S>>().store_slice(output);
                }
                Some(())
            }
        };
        let table = |at: usize| {
            let t = u8x16::from_slice(simd, &config.offset_lut[at * 16..at * 16 + 16]);
            simd.combine_u8x16(t, t)
        };
        let first_table = table(0);
        let lookup = |index: u8x32<S>| {
            let low = index & 15;
            let mut offset = first_table.swizzle_dyn_within_blocks(low);
            for block in 1..blocks {
                let entries = table(block).swizzle_dyn_within_blocks(low);
                offset = index
                    .simd_gt((16 * block - 1) as u8)
                    .select(entries, offset);
            }
            offset
        };

        let (min, max) = tile_clamp;
        let radius = dx0.unsigned_abs().max(dx1.unsigned_abs());
        let safe_start = (min + radius).div_ceil(1 << SUB_X);
        let first = if x_start < safe_start {
            (x_start + GROUP).max(safe_start).min(x_end)
        } else {
            x_start
        };
        let reach = (max + 1)
            .min(center_row.len())
            .min(row0.len())
            .min(row1.len());
        let last = x_end.min(reach.saturating_sub(radius) >> SUB_X);
        let end = first + (last.saturating_sub(first) / GROUP) * GROUP;
        if first < end {
            let range = |dx: isize| {
                Some(
                    (first << SUB_X).checked_add_signed(dx)?
                        ..(end << SUB_X).checked_add_signed(dx)?,
                )
            };
            let wide_lanes = center_row
                .get(range(0)?)?
                .chunks_exact(2 * step)
                .zip(row0.get(range(dx0)?)?.chunks_exact(2 * step))
                .zip(row1.get(range(dx1)?)?.chunks_exact(2 * step))
                .zip(destination.get_mut(first..end)?.as_chunks_mut::<GROUP>().0);
            for (((centers, tap0), tap1), output) in wide_lanes {
                add(lookup(wide_index(centers, tap0, tap1)?), output)?;
            }
        }
        if first == x_start && end == x_end {
            return Some(());
        }
        let [a, b, c] = &mut [[L::default(); 2 * GROUP]; 3];
        for (start, stop) in [(x_start, first), (end, x_end)] {
            for (i, samples) in destination
                .get_mut(start..stop)?
                .chunks_mut(GROUP)
                .enumerate()
            {
                let at = ((start + i * GROUP) << SUB_X) as isize;
                let center = ccso_taps(center_row, at, tile_clamp, &mut a[..2 * step])?;
                let tap0 = ccso_taps(row0, at + dx0, tile_clamp, &mut b[..2 * step])?;
                let tap1 = ccso_taps(row1, at + dx1, tile_clamp, &mut c[..2 * step])?;
                let offset = lookup(wide_index(center, tap0, tap1)?);
                if let Some(output) = samples.first_chunk_mut::<GROUP>() {
                    add(offset, output)?;
                } else {
                    let mut group = [D::default(); GROUP];
                    group[..samples.len()].copy_from_slice(samples); // splot-copy-ok: one partial CCSO group
                    add(offset, &mut group)?;
                    samples.copy_from_slice(&group[..samples.len()]); // splot-copy-ok: one partial CCSO group
                }
            }
        }
        Some(())
    })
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
    curr_luma: FramePlane<'_, T>,
    y: isize,
    min_y: usize,
    max_y: usize,
) -> Result<&'_ [T], CcsoError> {
    let sy = y.clamp(min_y as isize, max_y as isize) as usize;
    curr_luma.row(sy).ok_or(CcsoError::Geometry)
}

fn luma_tile_clamp(starts: Option<&[u32]>, mi: usize, frame_max: usize) -> (usize, usize) {
    let (start_mi, end_mi) = super::cdef::tile_span(starts, mi, usize::MAX);
    if starts.is_none() {
        return (0, frame_max);
    }
    let min = (start_mi * MI_SIZE).min(frame_max);
    let max = (end_mi * MI_SIZE).saturating_sub(1).min(frame_max);
    (min, max.max(min))
}

#[cfg(test)]
fn ccso_score(diff: i32, quant_step: i32, edge_clf: bool) -> usize {
    if diff > quant_step && !edge_clf {
        2
    } else {
        usize::from(diff >= -quant_step)
    }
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
