// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use fearless_simd::{Simd, i8x16, i8x32, i16x16, prelude::*, u8x16, u8x32, u16x16};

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
pub(crate) const CCSO_OFFSET: [i32; 8] = [0, 1, -1, 3, -3, 7, -7, -10];

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CcsoUnitGrid {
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

    pub(crate) fn new(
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

    pub(crate) const fn shift(&self) -> u32 {
        self.shift
    }

    pub(crate) const fn grid_rows(&self) -> usize {
        self.grid_rows
    }

    pub(crate) const fn grid_cols(&self) -> usize {
        self.grid_cols
    }

    pub(crate) fn plane_blocks(&self, plane: usize) -> Option<&[u8]> {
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

/// Offset table entries a CCSO index reaches: § 5.18.7.12 codes at most
/// 3 x 3 edge classes x 8 bands, or 64 bands alone.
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
        let saved = match bru_modes {
            Some(modes) => Some(bru_inactive_runs(destination, prepared, modes, None)?),
            None => None,
        };
        ccso_apply(
            backend,
            destination,
            luma,
            plane,
            prepared,
            grid,
            lossless_grid,
            tile_starts,
        )?;
        if let (Some(modes), Some(saved)) = (bru_modes, saved) {
            bru_inactive_runs(destination, prepared, modes, Some(&saved))?;
        }
    }
    Ok(())
}

/// Saves (`restore == None`) or puts back the samples of `destination` that
/// lie in superblocks whose `bru_mode` is not `BRU_ACTIVE`, which § 7.19
/// leaves unfiltered.
fn bru_inactive_runs<D: ReconSample>(
    destination: &mut StripePlane<D>,
    config: &CcsoPlaneConfig,
    modes: &crate::filters::bru::BruModeMap,
    restore: Option<&[D]>,
) -> Result<Vec<D>, CcsoError> {
    let end_y = destination.end_y().ok_or(CcsoError::Geometry)?;
    let width = destination.width();
    let sb_w = (modes.sb_samples() >> config.sub_x).max(1);
    let mut saved = Vec::new();
    let mut at = 0;
    for y in destination.origin_y()..end_y {
        let row = destination.row_mut(y).ok_or(CcsoError::Workspace)?;
        for x in (0..width).step_by(sb_w) {
            if modes.active((y << config.sub_y) / MI_SIZE, (x << config.sub_x) / MI_SIZE) {
                continue;
            }
            let samples = row
                .get_mut(x..width.min(x + sb_w))
                .ok_or(CcsoError::Workspace)?;
            match restore {
                Some(stored) => {
                    let stored = stored
                        .get(at..at + samples.len())
                        .ok_or(CcsoError::Workspace)?;
                    samples.copy_from_slice(stored);
                }
                None => saved
                    .try_reserve(samples.len())
                    .map(|()| saved.extend_from_slice(samples))
                    .map_err(|_| CcsoError::Workspace)?,
            }
            at += samples.len();
        }
    }
    Ok(saved)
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
        )?;
        workspace
            .write_rect_with(
                backend,
                plane_id,
                PlaneRect::new(0, 0, width, height).map_err(|_| CcsoError::Geometry)?,
                filtered.samples(),
                width,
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
    let first_unit_y = destination.origin_y() / config.blk_h * config.blk_h;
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
    for y in (first_unit_y..destination_end_y).step_by(config.blk_h) {
        let (min_luma_y, max_luma_y) =
            luma_tile_clamp(tile_rows, (y << config.sub_y) / MI_SIZE, frame_max_luma_y);
        let unit_row = (y << config.sub_y) >> config.ccso_luma_log2;
        let unit = |x: usize| {
            let enabled = grid.block_value(
                plane,
                unit_row,
                (x << config.sub_x) >> config.ccso_luma_log2,
            );
            let clamp = luma_tile_clamp(tile_cols, (x << config.sub_x) / MI_SIZE, frame_max_luma_x);
            (enabled != 0, clamp)
        };
        let mut next = 0;
        while next < width {
            let x = next;
            let (enabled, (min_luma_x, max_luma_x)) = unit(x);
            next = x.saturating_add(config.blk_w);
            if !enabled {
                continue;
            }
            while next < width && unit(next) == (true, (min_luma_x, max_luma_x)) {
                next = next.saturating_add(config.blk_w);
            }
            let y_start = destination.origin_y().max(y);
            let y_end = destination_end_y.min(y.saturating_add(config.blk_h));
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
                let (simd_start, simd_end) = ccso_simd_row(
                    backend,
                    plane_row,
                    center_row,
                    offset_rows,
                    x,
                    x_end,
                    clamp,
                    config,
                );
                for span in [(x, simd_start), (simd_end, x_end)] {
                    ccso_edge_span(
                        backend,
                        plane_row,
                        center_row,
                        offset_rows,
                        span,
                        clamp,
                        config,
                    )
                    .ok_or(CcsoError::Geometry)?;
                }
                if lossless_grid.is_some() {
                    lossless_runs(plane_row, true, &mut lossless_saved)
                        .ok_or(CcsoError::Workspace)?;
                }
            }
        }
    }
    Ok(())
}

/// Destination columns an edge group stands after in its staging row: the
/// taps of the group, one whole chunk of [`ccso_simd_row`], then stay in it.
const CCSO_EDGE_PAD: usize = 2;

/// Luma samples one edge group reads: two per staged destination column, and
/// the tap reach.
const CCSO_EDGE_LUMA: usize = 2 * (CCSO_EDGE_PAD + CCSO_LANES) + 4;

/// Filters destination columns `start..end`, whose taps the § 7.19.1 luma
/// range `(min, max)` cuts, in 16-column groups through [`ccso_simd_row`]:
/// each group reads copies of its luma rows with the range's edge samples
/// repeated past it, so the kernel's taps need no clamp.
fn ccso_edge_span<D: ReconSample, L: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    destination: &mut [D],
    center_row: &[L],
    offset_rows: Option<(&[L], &[L])>,
    (start, end): (usize, usize),
    (min, max): (usize, usize),
    config: &CcsoPlaneConfig,
) -> Option<()> {
    let stage = |row: &[L], origin: isize, out: &mut [L; CCSO_EDGE_LUMA]| -> Option<()> {
        let (low, high) = (*row.get(min)?, *row.get(max)?);
        let left = (min as isize - origin).clamp(0, CCSO_EDGE_LUMA as isize) as usize;
        let inside = row
            .get(min.max(origin.max(0) as usize)..=max)
            .unwrap_or_default();
        let inside = inside.get(..inside.len().min(CCSO_EDGE_LUMA - left))?;
        out[..left].fill(low);
        out[left..left + inside.len()].copy_from_slice(inside); // splot-copy-ok: the taps of one CCSO edge group
        out[left + inside.len()..].fill(high);
        Some(())
    };
    let mut x = start;
    while x < end {
        let n = (end - x).min(CCSO_LANES);
        let origin = (x as isize - CCSO_EDGE_PAD as isize) << config.sub_x;
        let mut luma = [[L::default(); CCSO_EDGE_LUMA]; 3];
        let [center, tap0, tap1] = &mut luma;
        stage(center_row, origin, center)?;
        if let Some((row0, row1)) = offset_rows {
            stage(row0, origin, tap0)?;
            stage(row1, origin, tap1)?;
        }
        let mut group = [D::default(); CCSO_EDGE_PAD + CCSO_LANES];
        let samples = destination.get(x..x + n)?;
        group[CCSO_EDGE_PAD..CCSO_EDGE_PAD + n].copy_from_slice(samples); // splot-copy-ok: one CCSO edge group
        let taps = offset_rows.map(|_| (&tap0[..], &tap1[..]));
        let filtered = ccso_simd_row(
            backend,
            &mut group,
            &center[..],
            taps,
            CCSO_EDGE_PAD,
            CCSO_EDGE_PAD + CCSO_LANES,
            (0, CCSO_EDGE_LUMA - 1),
            config,
        );
        if filtered != (CCSO_EDGE_PAD, CCSO_EDGE_PAD + CCSO_LANES) {
            return None;
        }
        destination
            .get_mut(x..x + n)?
            .copy_from_slice(&group[CCSO_EDGE_PAD..CCSO_EDGE_PAD + n]); // splot-copy-ok: one CCSO edge group
        x += n;
    }
    Some(())
}

const CCSO_LANES: usize = 16;

/// The first lanes of `samples`, widened to `u16`.
#[expect(clippy::inline_always)]
#[inline(always)]
fn load_lanes<S: Simd, D: ReconSample>(simd: S, samples: &[D]) -> Option<u16x16<S>> {
    if let Some(bytes) = D::u8_slice(samples) {
        let (low, high) = simd.widen_u8x16(u8x16::from_slice(simd, bytes.get(..CCSO_LANES)?));
        return Some(simd.combine_u16x8(low, high));
    }
    Some(u16x16::from_slice(
        simd,
        D::u16_slice(samples)?.get(..CCSO_LANES)?,
    ))
}

/// Stores `lanes`, which fit `D`, into the first lanes of `samples`.
#[expect(clippy::inline_always)]
#[inline(always)]
fn store_lanes<S: Simd, D: ReconSample>(lanes: u16x16<S>, samples: &mut [D]) {
    if let Some(bytes) = D::u8_slice_mut(samples).and_then(|bytes| bytes.get_mut(..CCSO_LANES)) {
        let (low, high) = lanes.simd.split_u16x16(lanes);
        lanes.simd.narrow_u16x8(low, high).store_slice(bytes);
    } else if let Some(samples) =
        D::u16_slice_mut(samples).and_then(|samples| samples.get_mut(..CCSO_LANES))
    {
        lanes.store_slice(samples);
    }
}

/// Loads a vector of luma from the start of `row`; with `SUB_X == 1` it
/// keeps the even columns, the luma a 2:1 chroma row samples.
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

/// Vectorises one CCSO row and returns the column span it filtered;
/// [`ccso_edge_span`] covers the columns on either side.
///
/// `tile_clamp` is the § 7.19.1 luma range every tap is clamped to
/// ([`docs/spec/av2/1.0.0/07-decoding-process.md`](../../../../docs/spec/av2/1.0.0/07-decoding-process.md));
/// the vector loop cannot clamp per lane, so its span keeps the centre and
/// every tap inside that range.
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
) -> (usize, usize) {
    let args = (destination, center_row, offset_rows, x_start, x_end);
    splot_core::with_simd!(backend, simd => match config.sub_x {
        0 => ccso_lanes_span::<_, D, L, 0>(simd, args, tile_clamp, config),
        1 => ccso_lanes_span::<_, D, L, 1>(simd, args, tile_clamp, config),
        _ => (x_end, x_end),
    })
}

/// The row arguments of [`ccso_lanes_span`]: the destination row, the
/// centre and tap luma rows, and the destination columns to filter.
type CcsoRowArgs<'a, D, L> = (
    &'a mut [D],
    &'a [L],
    Option<(&'a [L], &'a [L])>,
    usize,
    usize,
);

/// Classifies `s - c >= -q` as `s + q >= c` and `s - c > q` as `s > c + q` in
/// saturating lanes as wide as the luma samples; saturation cannot flip
/// either compare. With 8-bit luma, `q` saturates to 255, which flips
/// neither compare either, because no 8-bit difference reaches 256. Each
/// class adds its weight in the offset table index once per compare that
/// holds, and the offsets come from 16-entry table blocks by byte shuffles.
///
/// After the whole chunks, one more chunk ends at the last column whose taps
/// stay in range. It overlaps the filtered columns, and only its lanes past
/// them, which start at or after `first`, take the new samples.
#[expect(clippy::inline_always)]
#[inline(always)]
fn ccso_lanes_span<S: Simd, D: ReconSample, L: ReconSample, const SUB_X: usize>(
    simd: S,
    (destination, center_row, offset_rows, x_start, x_end): CcsoRowArgs<'_, D, L>,
    tile_clamp: (usize, usize),
    config: &CcsoPlaneConfig,
) -> (usize, usize) {
    splot_core::in_scope!(simd, {
        let (min_luma_x, max_luma_x) = tile_clamp;
        let (dx0, dx1) = match offset_rows {
            None => (0, 0),
            Some(_) => (config.sample_offsets[0].0, config.sample_offsets[1].0),
        };
        let min_dx = dx0.min(dx1).min(0);
        let max_dx = dx0.max(dx1).max(0);
        let first = ((min_luma_x as isize - min_dx).max(0) as usize)
            .div_ceil(1 << SUB_X)
            .max(x_start)
            .min(x_end);
        let left_edge = first > x_start && x_end >= x_start + CCSO_LANES;
        let first = if left_edge {
            x_start + CCSO_LANES
        } else {
            first
        };
        let first_luma = first << SUB_X;
        let last_tap = max_luma_x as isize - max_dx - ((CCSO_LANES - 1) << SUB_X) as isize;
        let step = CCSO_LANES << SUB_X;
        let (row0, row1) = offset_rows.unwrap_or((center_row, center_row));
        let whole_steps = |row: &[L], dx: isize| {
            row.len().saturating_sub(first_luma.wrapping_add_signed(dx)) / step
        };
        let count = ((x_end - first) / CCSO_LANES)
            .min(match usize::try_from(last_tap - first_luma as isize) {
                Ok(reach) => reach / step + 1,
                Err(_) => 0,
            })
            .min(whole_steps(center_row, 0))
            .min(whole_steps(row0, dx0))
            .min(whole_steps(row1, dx1));
        let span = {
            #[inline(always)]
            |dx: isize| {
                let start = first_luma.wrapping_add_signed(dx);
                start..start + count * step
            }
        };
        let (Some(centers), Some(taps0), Some(taps1), Some(outputs)) = (
            center_row.get(span(0)),
            row0.get(span(dx0)),
            row1.get(span(dx1)),
            destination.get_mut(first..first + count * CCSO_LANES),
        ) else {
            return (first, first);
        };
        let tables: [u8x16<S>; CCSO_LUT_LEN / 16] = core::array::from_fn(|block| {
            u8x16::from_slice(simd, &config.offset_lut[16 * block..16 * block + 16])
        });
        let blocks = config.lut_blocks;
        let (class_weight0, class_weight1) =
            (config.max_edge_interval * config.max_band, config.max_band);
        let quant_step = u16x16::splat(simd, config.quant_step as u16);
        let edge_u16 = {
            #[inline(always)]
            |source: u16x16<S>, centers: u16x16<S>, weight: usize| {
                let (weight, zero) = (u16x16::splat(simd, weight as u16), u16x16::splat(simd, 0));
                let class = source
                    .saturating_add(quant_step)
                    .simd_ge(centers)
                    .select(weight, zero);
                if config.edge_clf {
                    return class;
                }
                class
                    + source
                        .simd_gt(centers.saturating_add(quant_step))
                        .select(weight, zero)
            }
        };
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
                    index = index
                        + edge_u16(load(row0)?, centers, class_weight0)
                        + edge_u16(load(row1)?, centers, class_weight1);
                }
                let (low, high) = simd.split_u16x16(index);
                Some(simd.narrow_u16x8(low, high))
            }
        };
        let quant_step = u8x16::splat(simd, config.quant_step.clamp(0, 255) as u8);
        let edge_u8 = {
            #[inline(always)]
            |source: u8x16<S>, centers: u8x16<S>, weight: usize| {
                let (weight, zero) = (u8x16::splat(simd, weight as u8), u8x16::splat(simd, 0));
                let class = source
                    .saturating_add(quant_step)
                    .simd_ge(centers)
                    .select(weight, zero);
                if config.edge_clf {
                    return class;
                }
                class
                    + source
                        .simd_gt(centers.saturating_add(quant_step))
                        .select(weight, zero)
            }
        };
        let index_u8 = {
            #[inline(always)]
            |rows: [&[L]; 3]| -> Option<u8x16<S>> {
                let [center, row0, row1] = rows;
                let load = {
                    #[inline(always)]
                    |row| ccso_luma::<S, u8x16<S>, SUB_X>(simd, L::u8_slice(row)?)
                };
                let centers = load(center)?;
                let mut index = match config.band_shift {
                    shift @ 0..8 => centers >> u32::from(shift),
                    _ => u8x16::splat(simd, 0),
                };
                if offset_rows.is_some() {
                    index = index
                        + edge_u8(load(row0)?, centers, class_weight0)
                        + edge_u8(load(row1)?, centers, class_weight1);
                }
                Some(index)
            }
        };
        let max_sample = i16x16::splat(simd, config.max_sample as i16);
        let filter = {
            #[inline(always)]
            |rows: [&[L]; 3], output: &[D]| -> Option<u16x16<S>> {
                let index = if L::u8_slice(rows[0]).is_some() {
                    index_u8(rows)
                } else {
                    index_u16(rows)
                }?;
                let offset = ccso_lookup(&tables, blocks, index).bitcast::<i8x16<S>>();
                let offset = simd.widen_i8x32(simd.combine_i8x16(offset, offset)).0;
                Some(
                    (load_lanes(simd, output)?.bitcast::<i16x16<S>>() + offset)
                        .max(i16x16::splat(simd, 0))
                        .min(max_sample)
                        .bitcast(),
                )
            }
        };
        let mut x = first;
        if count >= 2 {
            let tables = tables.map(|table| simd.combine_u8x16(table, table));
            let quant_step = u8x32::splat(simd, config.quant_step.clamp(0, 255) as u8);
            let edge = {
                #[inline(always)]
                |source: u8x32<S>, centers: u8x32<S>, weight: usize| {
                    let (weight, zero) = (u8x32::splat(simd, weight as u8), u8x32::splat(simd, 0));
                    let class = source
                        .saturating_add(quant_step)
                        .simd_ge(centers)
                        .select(weight, zero);
                    if config.edge_clf {
                        return class;
                    }
                    class
                        + source
                            .simd_gt(centers.saturating_add(quant_step))
                            .select(weight, zero)
                }
            };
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
                    let (centers, row0, row1) = (luma(centers)?, luma(taps0)?, luma(taps1)?);
                    let mut index = match config.band_shift {
                        shift @ 0..8 => centers >> u32::from(shift),
                        _ => u8x32::splat(simd, 0),
                    };
                    if offset_rows.is_some() {
                        index = index
                            + edge(row0, centers, class_weight0)
                            + edge(row1, centers, class_weight1);
                    }
                    Some(index)
                }
            };
            let wide_lanes = centers
                .chunks_exact(2 * step)
                .zip(taps0.chunks_exact(2 * step))
                .zip(taps1.chunks_exact(2 * step))
                .zip(outputs.as_chunks_mut::<{ 2 * CCSO_LANES }>().0);
            let add = {
                #[inline(always)]
                |offset: u8x32<S>, output: &mut [D; 2 * CCSO_LANES]| {
                    let offset = offset.bitcast::<i8x32<S>>();
                    if let Some(bytes) = D::u8_slice_mut(output) {
                        let zero = i8x32::splat(simd, 0);
                        let (up, down) = (offset.max(zero), (zero - offset).max(zero));
                        u8x32::from_slice(simd, bytes)
                            .saturating_add(up.bitcast::<u8x32<S>>())
                            .saturating_sub(down.bitcast::<u8x32<S>>())
                            .store_slice(bytes);
                        return;
                    }
                    let (low, high) = simd.widen_i8x32(offset);
                    let (outputs, _) = output.as_chunks_mut::<CCSO_LANES>();
                    for (output, offset) in outputs.iter_mut().zip([low, high]) {
                        let Some(lanes) = load_lanes(simd, output) else {
                            break;
                        };
                        let lanes = (lanes.bitcast::<i16x16<S>>() + offset)
                            .max(i16x16::splat(simd, 0))
                            .min(max_sample);
                        store_lanes(lanes.bitcast(), output);
                    }
                }
            };
            let chunk = (&tables, wide_index, add);
            x += match blocks {
                1 => ccso_wide_chunks::<_, D, L, 1>(wide_lanes, chunk),
                2 => ccso_wide_chunks::<_, D, L, 2>(wide_lanes, chunk),
                3 => ccso_wide_chunks::<_, D, L, 3>(wide_lanes, chunk),
                4 => ccso_wide_chunks::<_, D, L, 4>(wide_lanes, chunk),
                _ => ccso_wide_chunks::<_, D, L, 5>(wide_lanes, chunk),
            };
        }
        let done = (x - first) / CCSO_LANES * step;
        let lanes = centers
            .get(done..)
            .unwrap_or_default()
            .chunks_exact(step)
            .zip(taps0.get(done..).unwrap_or_default().chunks_exact(step))
            .zip(taps1.get(done..).unwrap_or_default().chunks_exact(step))
            .zip(
                outputs
                    .get_mut(x - first..)
                    .unwrap_or_default()
                    .chunks_exact_mut(CCSO_LANES),
            );
        for (((centers, taps0), taps1), output) in lanes {
            let Some(samples) = filter([centers, taps0, taps1], output) else {
                break;
            };
            store_lanes(samples, output);
            x += CCSO_LANES;
        }
        let tail_end = x_end.min(match usize::try_from(max_luma_x as isize - max_dx) {
            Ok(last) => (last >> SUB_X) + 1,
            Err(_) => 0,
        });
        if tail_end > x
            && let Some(start) = tail_end.checked_sub(CCSO_LANES)
            && start <= x
            && let luma = start << SUB_X
            && let (Some(centers), Some(taps0), Some(taps1), Some(output)) = (
                center_row.get(luma..).and_then(|row| row.get(..step)),
                row0.get(luma.wrapping_add_signed(dx0)..)
                    .and_then(|row| row.get(..step)),
                row1.get(luma.wrapping_add_signed(dx1)..)
                    .and_then(|row| row.get(..step)),
                destination
                    .get_mut(start..)
                    .and_then(|row| row.first_chunk_mut::<CCSO_LANES>()),
            )
            && let Some(samples) = filter([centers, taps0, taps1], output)
        {
            let done = x - start;
            let mut lanes = [D::default(); CCSO_LANES];
            store_lanes(samples, &mut lanes);
            output[done..].copy_from_slice(&lanes[done..]);
            x = tail_end;
        }
        let edge =
            |at: usize, staged: &mut [[L; 2 * CCSO_LANES]; 3], output: &[D]| -> Option<u16x16<S>> {
                let luma = (at << SUB_X) as isize;
                let [center, tap0, tap1] = staged;
                let center = edge_taps::<S, L, SUB_X>(simd, center_row, luma, tile_clamp, center)?;
                let tap0 = edge_taps::<S, L, SUB_X>(simd, row0, luma + dx0, tile_clamp, tap0)?;
                let tap1 = edge_taps::<S, L, SUB_X>(simd, row1, luma + dx1, tile_clamp, tap1)?;
                filter([center, tap0, tap1], output.get(at..at + CCSO_LANES)?)
            };
        let mut span = (first, x);
        if x < x_end
            && x_end >= x_start + CCSO_LANES
            && x >= first
            && let at = x_end - CCSO_LANES
            && let Some(samples) = edge(at, &mut [[L::default(); 2 * CCSO_LANES]; 3], destination)
            && let Some(output) = destination
                .get_mut(at..)
                .and_then(<[D]>::first_chunk_mut::<CCSO_LANES>)
        {
            let new = u16x16::from_slice(simd, &CCSO_LANE_INDEX)
                .simd_ge(u16x16::splat(simd, (x - at) as u16));
            let samples = new.select(samples, load_lanes(simd, output).unwrap_or(samples));
            store_lanes(samples, output);
            span.1 = x_end;
        }
        if left_edge
            && let Some(samples) = edge(
                x_start,
                &mut [[L::default(); 2 * CCSO_LANES]; 3],
                destination,
            )
            && let Some(output) = destination
                .get_mut(x_start..)
                .and_then(<[D]>::first_chunk_mut::<CCSO_LANES>)
        {
            store_lanes(samples, output);
            span.0 = x_start;
        }
        span
    })
}

/// The offsets that `index` picks from the first `blocks` 16-entry blocks
/// of `tables`; an index below 80 compares the same signed or unsigned.
#[expect(clippy::inline_always)]
#[inline(always)]
fn ccso_lookup<S: Simd, V: SimdInt<S, Element = u8, ByteVector = V>>(
    tables: &[V; CCSO_LUT_LEN / 16],
    blocks: usize,
    index: V,
) -> V {
    let low = index & 15;
    let mut offset = tables[0].swizzle_dyn_within_blocks(low);
    for (block, &table) in (1u8..).zip(&tables[1..]) {
        if usize::from(block) >= blocks {
            break;
        }
        let entries = table.swizzle_dyn_within_blocks(low);
        offset = index.simd_gt(16 * block - 1).select(entries, offset);
    }
    offset
}

/// Filters the 32-column chunks of `chunks` with a `BLOCKS`-block offset
/// table, fixed per instance so the loop does not branch on it, and returns
/// the columns it filtered.
#[expect(clippy::inline_always)]
#[inline(always)]
fn ccso_wide_chunks<'a, S: Simd, D: ReconSample, L: ReconSample, const BLOCKS: usize>(
    chunks: impl Iterator<Item = (((&'a [L], &'a [L]), &'a [L]), &'a mut [D; 2 * CCSO_LANES])>,
    (tables, index, add): (
        &[u8x32<S>; CCSO_LUT_LEN / 16],
        impl Fn(&[L], &[L], &[L]) -> Option<u8x32<S>>,
        impl Fn(u8x32<S>, &mut [D; 2 * CCSO_LANES]),
    ),
) -> usize {
    let mut done = 0;
    for (((centers, taps0), taps1), output) in chunks {
        let Some(index) = index(centers, taps0, taps1) else {
            break;
        };
        add(ccso_lookup(tables, BLOCKS, index), output);
        done += 2 * CCSO_LANES;
    }
    done
}

/// The lane numbers of a CCSO chunk.
const CCSO_LANE_INDEX: [u16; CCSO_LANES] = {
    let mut lanes = [0; CCSO_LANES];
    let mut lane = 0;
    while lane < CCSO_LANES {
        lanes[lane] = lane as u16;
        lane += 1;
    }
    lanes
};

/// The `CCSO_LANES << SUB_X` luma samples a CCSO chunk reads from `start`,
/// whose used samples (every `1 << SUB_X`th) each take the sample clamped
/// to the § 7.19.1 range `(min, max)`. A chunk inside the range reads the
/// row itself; one that crosses one edge by up to three used samples takes
/// one load inside the range and a lane slide that repeats the edge
/// sample, stored in `staged` with its used samples in place. `None` for any
/// other chunk.
#[expect(clippy::inline_always)]
#[inline(always)]
fn edge_taps<'a, S: Simd, L: ReconSample, const SUB_X: usize>(
    simd: S,
    row: &'a [L],
    start: isize,
    (min, max): (usize, usize),
    staged: &'a mut [L; 2 * CCSO_LANES],
) -> Option<&'a [L]> {
    let step = CCSO_LANES << SUB_X;
    let last = start + ((CCSO_LANES - 1) << SUB_X) as isize;
    let (min_i, max_i) = (min as isize, max as isize);
    if start >= min_i && last <= max_i {
        let start = usize::try_from(start).ok()?;
        return row.get(start..start + step);
    }
    let (left, load, offset) = if start < min_i && last <= max_i {
        (true, min, start - min_i)
    } else if start >= min_i && last > max_i {
        let load = (max + 1).checked_sub(step).filter(|&load| load >= min)?;
        (false, load, start - load as isize)
    } else {
        return None;
    };
    let parity = (offset & 1) as usize * SUB_X;
    let lanes = if left {
        (parity as isize - offset) >> SUB_X
    } else {
        offset >> SUB_X
    };
    let lanes = usize::try_from(lanes).ok().filter(|&lanes| lanes <= 3)?;
    let source = row.get(load..load + step)?;
    macro_rules! slid {
        ($ty:ident, $slide:ident, $unzip_low:ident, $unzip_high:ident, $zip_low:ident, $zip_high:ident, $source:expr, $staged:expr, $edge:expr) => {{
            let loaded = $ty::from_slice(simd, &$source[..CCSO_LANES]);
            let half = if SUB_X == 0 {
                loaded
            } else {
                let high = $ty::from_slice(simd, &$source[CCSO_LANES..2 * CCSO_LANES]);
                if parity == 0 {
                    simd.$unzip_low(loaded, high)
                } else {
                    simd.$unzip_high(loaded, high)
                }
            };
            let edge = $ty::splat(simd, $edge);
            let needed = match (left, lanes) {
                (true, 1) => simd.$slide::<{ CCSO_LANES - 1 }>(edge, half),
                (true, 2) => simd.$slide::<{ CCSO_LANES - 2 }>(edge, half),
                (true, 3) => simd.$slide::<{ CCSO_LANES - 3 }>(edge, half),
                (true, _) => half,
                (false, 0) => half,
                (false, 1) => simd.$slide::<1>(half, edge),
                (false, 2) => simd.$slide::<2>(half, edge),
                (false, _) => simd.$slide::<3>(half, edge),
            };
            if SUB_X == 0 {
                needed.store_slice(&mut $staged[..CCSO_LANES]);
            } else {
                simd.$zip_low(needed, needed)
                    .store_slice(&mut $staged[..CCSO_LANES]);
                simd.$zip_high(needed, needed)
                    .store_slice(&mut $staged[CCSO_LANES..]);
            }
        }};
    }
    let (low, high) = (*row.get(min)?, *row.get(max)?);
    let edge = if left { low } else { high };
    if let (Some(source), Some(staged)) = (L::u8_slice(source), L::u8_slice_mut(&mut staged[..])) {
        let edge = u8::try_from(edge.to_u16()).ok()?;
        slid!(
            u8x16,
            slide_u8x16,
            unzip_low_u8x16,
            unzip_high_u8x16,
            zip_low_u8x16,
            zip_high_u8x16,
            source,
            staged,
            edge
        );
    } else {
        let (source, staged) = (L::u16_slice(source)?, L::u16_slice_mut(&mut staged[..])?);
        slid!(
            u16x16,
            slide_u16x16,
            unzip_low_u16x16,
            unzip_high_u16x16,
            zip_low_u16x16,
            zip_high_u16x16,
            source,
            staged,
            edge.to_u16()
        );
    }
    staged.get(..step)
}

/// The § 5.18.7.12 `CcsoFilterOffset` table of a plane as `i8` bytes, in the
/// order of `ccso_offset_idx`.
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

/// Luma-sample clamp range for the tile containing `mi`.
///
/// § 7.19.1 keeps CCSO's luma taps inside the current tile when the frame sets
/// `disable_loopfilters_across_tiles`; without it the range is the picture.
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

pub(crate) fn ccso_sample_offsets(ext_filter: u8) -> Result<[(isize, isize); 2], CcsoError> {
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
pub(crate) enum CcsoError {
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
