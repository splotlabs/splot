// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.20.5 guided detail filter orchestration.

use splot_core::headers::frame::{FrameHeaderCore, RESTRICTED_ORDER_HINT, get_relative_dist};
pub use splot_recon::GDF_READ_RADIUS;
use splot_recon::{
    BitDepth, GDF_INTRA_REF_DST, GdfRunConfig, GdfTileScratch, LoopRestorationPlaneBounds,
    LoopRestorationSource, LoopRestorationSourceBounds, PlaneId, ReconSample, gdf_filter_run_with,
};

use crate::Result;
use crate::filters::source::{FramePlane, StripePlane};
use crate::support::reusable_scratch::with_reusable_scratch;

const MI_SIZE: usize = 4;
const GDF_TEST_STRIPE_OFF: usize = 8;
const GDF_TEST_STRIPE_SIZE: usize = 64;

fn gdf_stripe_end_for_tile(y: usize, tile_start: usize, tile_end: usize) -> Option<usize> {
    let local_y = y.checked_sub(tile_start)?;
    let stripe = local_y.checked_add(GDF_TEST_STRIPE_OFF)? / GDF_TEST_STRIPE_SIZE;
    let stripe_base = stripe
        .checked_mul(GDF_TEST_STRIPE_SIZE)?
        .checked_add(tile_start)?;
    let end = stripe_base
        .checked_add(GDF_TEST_STRIPE_SIZE - GDF_TEST_STRIPE_OFF)?
        .min(tile_end);
    (end > y).then_some(end)
}

pub fn stripe_ranges(
    core: &FrameHeaderCore,
    luma_height: usize,
) -> impl Iterator<Item = Result<(usize, usize)>> + '_ {
    let mut next = Some(0);
    std::iter::from_fn(move || {
        let y = next.take()?;
        let range = (|| {
            if luma_height == 0 {
                return Err(gdf_state_error());
            }
            let (tile_start, tile_end) = core
                .tile_info
                .as_ref()
                .map_or(Ok((0, luma_height - 1)), |tile| {
                    tile_axis_bounds(&tile.mi_row_starts, y, luma_height)
                })?;
            let tile_end = tile_end.checked_add(1).ok_or_else(gdf_state_error)?;
            let end =
                gdf_stripe_end_for_tile(y, tile_start, tile_end).ok_or_else(gdf_state_error)?;
            Ok((y, end))
        })();
        if let Ok((_, end)) = range
            && end < luma_height
        {
            next = Some(end);
        }
        Some(range)
    })
}

/// Lays a frame's stripe ranges into a list a previous frame left behind.
pub(crate) fn stripe_ranges_into(
    core: &FrameHeaderCore,
    luma_height: usize,
    ranges: &mut Vec<(usize, usize)>,
) -> Result<()> {
    ranges.clear();
    for range in stripe_ranges(core, luma_height) {
        ranges.push(range?);
    }
    Ok(())
}

#[derive(Default)]
struct GdfScratch {
    tile: GdfTileScratch,
    lossless: (Vec<u8>, Vec<u16>),
}

std::thread_local! {
    static GDF_SCRATCH: std::cell::RefCell<GdfScratch> =
        std::cell::RefCell::new(GdfScratch::default());
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GdfReferenceContext {
    current_order_hint: u32,
    ref_order_hints: [Option<u32>; 2],
}

impl GdfReferenceContext {
    pub fn from_reference_list(
        current_order_hint: u32,
        ref_frame_idx: &[u32],
        ref_state: &splot_core::headers::frame::ReferenceHeaderState,
    ) -> Self {
        let mut ref_order_hints = [None; 2];
        for (list_ref, &slot) in ref_frame_idx.iter().take(2).enumerate() {
            ref_order_hints[list_ref] = usize::try_from(slot)
                .ok()
                .and_then(|slot| ref_state.slot_facts_or_default(slot))
                .map(|f| f.order_hint);
        }
        Self {
            current_order_hint,
            ref_order_hints,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GdfBlockGrid {
    block_size: usize,
    rows: usize,
    cols: usize,
    values: Vec<u8>,
}

impl GdfBlockGrid {
    pub(crate) fn into_values(self) -> Vec<u8> {
        self.values
    }

    pub fn new(block_size: usize, rows: usize, cols: usize, values: Vec<u8>) -> Option<Self> {
        let expected = rows.checked_mul(cols)?;
        if block_size == 0
            || !block_size.is_multiple_of(MI_SIZE)
            || rows == 0
            || cols == 0
            || values.len() != expected
            || values.iter().any(|&value| value > 1)
        {
            return None;
        }
        Some(Self {
            block_size,
            rows,
            cols,
            values,
        })
    }

    fn enabled(&self, stripe_row: usize, x: usize) -> Option<bool> {
        let row = stripe_row.checked_mul(MI_SIZE)? / self.block_size;
        let col = x / self.block_size;
        if row >= self.rows || col >= self.cols {
            return None;
        }
        let index = row.checked_mul(self.cols)?.checked_add(col)?;
        self.values.get(index).map(|&value| value != 0)
    }

    fn enabled_run(
        &self,
        stripe_row: usize,
        x: usize,
        end: usize,
    ) -> Option<core::ops::Range<usize>> {
        let unit_end = |x: usize| ((x / self.block_size + 1) * self.block_size).min(end);
        let mut start = x;
        while start < end && !self.enabled(stripe_row, start)? {
            start = unit_end(start);
        }
        let mut stop = start;
        while stop < end && self.enabled(stripe_row, stop)? {
            stop = unit_end(stop);
        }
        Some(start..stop)
    }

    #[cfg(test)]
    pub(crate) fn enabled_unit_counts(&self) -> (usize, usize) {
        let enabled = self.values.iter().filter(|&&value| value != 0).count();
        (enabled, self.values.len())
    }
}

#[derive(Clone, Copy)]
pub(crate) struct GdfConfig {
    per_block: bool,
    qp_idx: usize,
    ref_dst_idx: usize,
    pix_scale: i32,
    max_sample: i32,
}

fn gdf_config(
    core: &FrameHeaderCore,
    block_grid: Option<&GdfBlockGrid>,
    bit_depth: BitDepth,
    reference: Option<GdfReferenceContext>,
) -> Result<Option<GdfConfig>> {
    let Some(gdf) = core.gdf_params.as_ref().filter(|gdf| gdf.gdf_frame_enable) else {
        return Ok(None);
    };
    let per_block = gdf.gdf_per_block.ok_or_else(gdf_state_error)?;
    if per_block && block_grid.is_none() {
        return Err(gdf_state_error());
    }
    let quant = core
        .quantization_params
        .as_ref()
        .ok_or_else(gdf_state_error)?;
    let frame_is_intra = core.frame_is_intra.ok_or_else(gdf_state_error)?;
    let qp_idx = gdf_qp_idx(
        quant.base_q_idx,
        bit_depth,
        frame_is_intra,
        gdf.gdf_pic_qc_idx,
    )?;
    let ref_dst_idx = if frame_is_intra {
        GDF_INTRA_REF_DST
    } else {
        gdf_inter_ref_dst_idx(reference.ok_or_else(gdf_state_error)?)
    };
    Ok(Some(GdfConfig {
        per_block,
        qp_idx,
        ref_dst_idx,
        pix_scale: i32::from(gdf.gdf_pic_scale_idx.unwrap_or(0)) + 1,
        max_sample: i32::from(bit_depth.max_sample()),
    }))
}

pub(crate) fn is_active(
    core: &FrameHeaderCore,
    block_grid: Option<&GdfBlockGrid>,
    bit_depth: BitDepth,
    reference: Option<GdfReferenceContext>,
) -> Result<bool> {
    gdf_config(core, block_grid, bit_depth, reference).map(|config| config.is_some())
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn apply_stripe<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    core: &FrameHeaderCore,
    deblocked_luma: FramePlane<'_, T>,
    separate_cdef_luma: Option<&StripePlane<T>>,
    cdef_overlap: &[StripePlane<T>],
    post_lr_luma: &mut StripePlane<T>,
    block_grid: Option<&GdfBlockGrid>,
    lossless_grid: Option<&crate::filters::lossless::LosslessBlockGrid>,
    bit_depth: BitDepth,
    disable_loopfilters_across_tiles: bool,
    reference: Option<GdfReferenceContext>,
    bru_modes: Option<&crate::filters::bru::BruModeMap>,
) -> Result<()> {
    let Some(config) = gdf_config(core, block_grid, bit_depth, reference)? else {
        return Ok(());
    };
    let (width, stride, frame_height, y) = (
        post_lr_luma.width(),
        post_lr_luma.stride(),
        post_lr_luma.frame_height(),
        post_lr_luma.origin_y(),
    );
    let end_y = post_lr_luma.end_y().ok_or_else(gdf_state_error)?;
    let height = end_y.checked_sub(y).ok_or_else(gdf_state_error)?;
    if deblocked_luma.width() != width
        || deblocked_luma.frame_height() != frame_height
        || separate_cdef_luma.is_some_and(|cdef_luma| {
            cdef_luma.width() != width
                || cdef_luma.frame_height() != frame_height
                || cdef_luma.origin_y() != y
                || cdef_luma.end_y() != Some(end_y)
        })
    {
        return Err(gdf_state_error());
    }
    let sep = separate_cdef_luma.map(|plane| (plane.samples(), plane.stride()));
    apply_stripe_rows(
        backend,
        config,
        core,
        (width, frame_height, y, height, stride),
        sep,
        post_lr_luma.samples_mut(),
        (block_grid, lossless_grid),
        bit_depth,
        disable_loopfilters_across_tiles,
        bru_modes,
        |src, row_y| match src {
            LoopRestorationSource::CurrFrame => deblocked_luma.row(row_y),
            LoopRestorationSource::CdefFrame => cdef_overlap.iter().find_map(|p| p.row(row_y)),
        },
    )
}

/// The § 7.20.5 `err` of every enabled luma sample of a stripe whose `output` holds
/// [`GDF_ERROR_BASE`] everywhere, written as `GDF_ERROR_BASE + err`.
#[expect(clippy::too_many_arguments)]
pub fn error_stripe(
    backend: splot_core::simd::SimdBackend,
    core: &FrameHeaderCore,
    (deblocked_y, deblocked_stride): (&[u16], usize),
    (cdef_y, cdef_stride): (&[u16], usize),
    (output, output_stride): (&mut [u16], usize),
    (width, frame_height, y, height): (usize, usize, usize, usize),
    block_grid: Option<&GdfBlockGrid>,
    bit_depth: BitDepth,
    disable_loopfilters_across_tiles: bool,
    reference: Option<GdfReferenceContext>,
    bru_modes: Option<&super::bru::BruModeMap>,
) -> Result<()> {
    let Some(config) = gdf_config(core, block_grid, bit_depth, reference)? else {
        return Ok(());
    };
    let config = GdfConfig {
        pix_scale: 1 << (12 - i32::from(bit_depth.bits())),
        max_sample: 2 * GDF_ERROR_BASE as i32 - 1,
        ..config
    };
    let sep_start = y.checked_mul(cdef_stride).ok_or_else(gdf_state_error)?;
    let sep = cdef_y.get(sep_start..).ok_or_else(gdf_state_error)?;
    apply_stripe_rows(
        backend,
        config,
        core,
        (width, frame_height, y, height, output_stride),
        Some((sep, cdef_stride)),
        output,
        (block_grid, None),
        bit_depth,
        disable_loopfilters_across_tiles,
        bru_modes,
        |src, row_y| {
            let (plane, stride) = match src {
                LoopRestorationSource::CurrFrame => (deblocked_y, deblocked_stride),
                LoopRestorationSource::CdefFrame => (cdef_y, cdef_stride),
            };
            let start = row_y.checked_mul(stride)?;
            plane.get(start..start.checked_add(width)?)
        },
    )
}

/// The base sample of [`error_stripe`]; every `err` table entry lies well inside
/// `-GDF_ERROR_BASE..GDF_ERROR_BASE`.
pub const GDF_ERROR_BASE: u16 = 1024;

#[expect(clippy::too_many_arguments)]
pub(crate) fn apply_stripe_rows<'a, T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    config: GdfConfig,
    core: &FrameHeaderCore,
    (width, frame_height, y, height, stride): (usize, usize, usize, usize, usize),
    separate_cdef: Option<(&'a [T], usize)>,
    output: &mut [T],
    (block_grid, lossless_grid): (
        Option<&GdfBlockGrid>,
        Option<&crate::filters::lossless::LosslessBlockGrid>,
    ),
    bit_depth: BitDepth,
    disable_loopfilters_across_tiles: bool,
    bru_modes: Option<&crate::filters::bru::BruModeMap>,
    external_row: impl Fn(LoopRestorationSource, usize) -> Option<&'a [T]>,
) -> Result<()> {
    if height < 2 || !height.is_multiple_of(2) || width == 0 {
        return Err(gdf_state_error());
    }
    let end_y = y.checked_add(height).ok_or_else(gdf_state_error)?;
    let (tile_start, tile_end) = core
        .tile_info
        .as_ref()
        .map_or(Ok((0, frame_height - 1)), |tile| {
            tile_axis_bounds(&tile.mi_row_starts, y, frame_height)
        })?;
    let tile_end = tile_end.checked_add(1).ok_or_else(gdf_state_error)?;
    if gdf_stripe_end_for_tile(y, tile_start, tile_end) != Some(end_y) {
        return Err(gdf_state_error());
    }
    let tile_columns = if disable_loopfilters_across_tiles {
        gdf_band_segments(
            core.tile_info
                .as_ref()
                .map(|tile| (tile.tile_cols, tile.mi_col_starts.as_ref())),
            width,
        )?
    } else {
        None
    };
    let segment_count = tile_columns.map_or(1, |starts| starts.len().saturating_sub(1));
    let stripe_row = gdf_stripe_row(core, y, frame_height)?;
    let mi_row = y / MI_SIZE;
    let tile_mi_row_end = tile_end.div_ceil(MI_SIZE);
    with_reusable_scratch(&GDF_SCRATCH, |scratch| {
        for segment_index in 0..segment_count {
            let (segment_x, segment_width) = if let Some(starts) = tile_columns {
                let end = segment_index.checked_add(2).ok_or_else(gdf_state_error)?;
                let window = starts.get(segment_index..end).ok_or_else(gdf_state_error)?;
                gdf_band_segment(window, width)?
            } else {
                (0, width)
            };
            let segment_end = segment_x
                .checked_add(segment_width)
                .ok_or_else(gdf_state_error)?;
            let mut next_x = segment_x;
            while next_x < segment_end {
                let active = if let Some(modes) = bru_modes {
                    let range =
                        bru_active_run(modes, mi_row, tile_mi_row_end, next_x, segment_end)?;
                    next_x = range.end;
                    range
                } else {
                    next_x = segment_end;
                    segment_x..segment_end
                };
                if active.is_empty() {
                    continue;
                }
                let mut active_x = active.start;
                while active_x < active.end {
                    let run = if config.per_block {
                        block_grid
                            .and_then(|grid| grid.enabled_run(stripe_row, active_x, active.end))
                            .ok_or_else(gdf_state_error)?
                    } else {
                        active.start..active.end
                    };
                    active_x = run.end;
                    if run.is_empty() {
                        continue;
                    }
                    let run_cfg = GdfRunConfig {
                        x: run.start,
                        y,
                        width: run.len(),
                        height,
                        frame_width: width,
                        base_stride: stride,
                        bit_depth,
                        qp_idx: config.qp_idx,
                        ref_dst_idx: config.ref_dst_idx,
                        pix_scale: config.pix_scale,
                        max_sample: config.max_sample,
                    };
                    let bounds = source_bounds(
                        core,
                        &run_cfg,
                        frame_height,
                        disable_loopfilters_across_tiles,
                    )?;
                    if let Some(grid) = lossless_grid {
                        keep_lossless_spans(grid, &run_cfg, output, &mut scratch.lossless, false)?;
                    }
                    if !gdf_filter_run_with(
                        backend,
                        &bounds,
                        &run_cfg,
                        separate_cdef,
                        output,
                        &mut scratch.tile,
                        &external_row,
                    ) {
                        return Err(gdf_state_error());
                    }
                    if let Some(grid) = lossless_grid {
                        keep_lossless_spans(grid, &run_cfg, output, &mut scratch.lossless, true)?;
                    }
                }
            }
        }
        Ok(())
    })
}

fn bru_active_run(
    modes: &crate::filters::bru::BruModeMap,
    mi_row: usize,
    tile_mi_row_end: usize,
    x: usize,
    end: usize,
) -> Result<core::ops::Range<usize>> {
    let sb_w = modes.sb_samples();
    let sb_end = |col_x: usize| ((col_x / sb_w + 1) * sb_w).min(end);
    let active = |col_x: usize| {
        modes
            .lr_stripe_active(mi_row, col_x / MI_SIZE, tile_mi_row_end)
            .ok_or_else(gdf_state_error)
    };
    let mut start = x;
    while start < end && !active(start)? {
        start = sb_end(start);
    }
    let mut stop = start;
    while stop < end && active(stop)? {
        stop = sb_end(stop);
    }
    Ok(start..stop)
}

#[cold]
fn keep_lossless_spans<T: ReconSample>(
    grid: &crate::filters::lossless::LosslessBlockGrid,
    run: &GdfRunConfig,
    samples: &mut [T],
    (eight, ten): &mut (Vec<u8>, Vec<u16>),
    restore: bool,
) -> Result<()> {
    let saved = T::depth_vec(eight, ten);
    if !restore {
        saved.clear();
    }
    let mut next = 0;
    let run_end = run.x + run.width;
    let mut row = 0;
    while row < run.height {
        let y = run.y + row;
        let rows_end = ((y / MI_SIZE + 1) * MI_SIZE - run.y).min(run.height);
        let mut x = run.x;
        while x < run_end {
            let cell_end = ((x / MI_SIZE + 1) * MI_SIZE).min(run_end);
            if !grid.plane_sample_lossless(PlaneId::Y, x, y, 0, 0) {
                x = cell_end;
                continue;
            }
            let mut end = cell_end;
            while end < run_end && grid.plane_sample_lossless(PlaneId::Y, end, y, 0, 0) {
                end = (end + MI_SIZE).min(run_end);
            }
            let len = end - x;
            for local_y in row..rows_end {
                let start = local_y * run.base_stride + x;
                let span = samples
                    .get_mut(start..start + len)
                    .ok_or_else(gdf_state_error)?;
                if restore {
                    span.copy_from_slice(saved.get(next..next + len).ok_or_else(gdf_state_error)?);
                    next += len;
                } else {
                    saved.try_reserve(len).map_err(|_| gdf_allocation_error())?;
                    saved.extend_from_slice(span);
                }
            }
            x = end;
        }
        row = rows_end;
    }
    Ok(())
}

pub fn gdf_stripe_row(core: &FrameHeaderCore, y: usize, luma_height: usize) -> Result<usize> {
    let frame_end_y = luma_height.checked_sub(1).ok_or_else(gdf_state_error)?;
    let tile_end_y = core.tile_info.as_ref().map_or(Ok(frame_end_y), |tile| {
        tile_axis_bounds(&tile.mi_row_starts, y, luma_height).map(|(_, end)| end)
    })?;
    let row = y / MI_SIZE;
    let stripe_row = row
        .checked_add(2)
        .map(|value| (value >> 4) << 4)
        .ok_or_else(gdf_state_error)?;
    Ok(stripe_row.min(tile_end_y / MI_SIZE))
}

fn gdf_band_segments(tile: Option<(u32, &[u32])>, luma_width: usize) -> Result<Option<&[u32]>> {
    let Some((tile_cols, mi_col_starts)) = tile else {
        return Ok(None);
    };
    let tile_cols = usize::try_from(tile_cols).map_err(|_| gdf_state_error())?;
    if mi_col_starts.len() != tile_cols.saturating_add(1) || luma_width == 0 {
        return Err(gdf_state_error());
    }
    let mut first_start = None;
    let mut previous_end = None;
    for window in mi_col_starts.windows(2) {
        let (start, width) = gdf_band_segment(window, luma_width)?;
        if previous_end.is_some_and(|end| end != start) {
            return Err(gdf_state_error());
        }
        first_start.get_or_insert(start);
        previous_end = start.checked_add(width);
    }
    if first_start != Some(0) || previous_end != Some(luma_width) {
        return Err(gdf_state_error());
    }
    Ok(Some(mi_col_starts))
}

fn gdf_band_segment(window: &[u32], luma_width: usize) -> Result<(usize, usize)> {
    let start = usize::try_from(window[0])
        .ok()
        .and_then(|v| v.checked_mul(MI_SIZE))
        .ok_or_else(gdf_state_error)?
        .min(luma_width);
    let end = usize::try_from(window[1])
        .ok()
        .and_then(|v| v.checked_mul(MI_SIZE))
        .ok_or_else(gdf_state_error)?
        .min(luma_width);
    let width = end
        .checked_sub(start)
        .filter(|&w| w != 0)
        .ok_or_else(gdf_state_error)?;
    Ok((start, width))
}

#[inline]
fn tile_axis_bounds(
    starts: &[u32],
    position: usize,
    frame_extent: usize,
) -> Result<(usize, usize)> {
    if position >= frame_extent {
        return Err(gdf_state_error());
    }
    let mi = position / MI_SIZE;
    let window = starts
        .windows(2)
        .find(|w| {
            usize::try_from(w[0]).is_ok_and(|s| s <= mi)
                && usize::try_from(w[1]).is_ok_and(|e| mi < e)
        })
        .ok_or_else(gdf_state_error)?;
    let start = usize::try_from(window[0])
        .ok()
        .and_then(|v| v.checked_mul(MI_SIZE))
        .ok_or_else(gdf_state_error)?;
    let end = usize::try_from(window[1])
        .ok()
        .and_then(|v| v.checked_mul(MI_SIZE))
        .map(|e| e.min(frame_extent))
        .and_then(|e| e.checked_sub(1))
        .filter(|&e| position >= start && position <= e)
        .ok_or_else(gdf_state_error)?;
    Ok((start, end))
}

fn source_bounds(
    core: &FrameHeaderCore,
    block: &GdfRunConfig,
    frame_height: usize,
    disable_loopfilters_across_tiles: bool,
) -> Result<LoopRestorationPlaneBounds> {
    let frame_end_x = block
        .frame_width
        .checked_sub(1)
        .ok_or_else(gdf_state_error)?;
    let frame_end_y = frame_height.checked_sub(1).ok_or_else(gdf_state_error)?;
    let (tile_start_x, tile_end_x, tile_start_y, tile_end_y) = if let Some(tile) =
        core.tile_info.as_ref()
    {
        let (start_x, end_x) = tile_axis_bounds(&tile.mi_col_starts, block.x, block.frame_width)?;
        let (start_y, end_y) = tile_axis_bounds(&tile.mi_row_starts, block.y, frame_height)?;
        (start_x, end_x, start_y, end_y)
    } else {
        (0, frame_end_x, 0, frame_end_y)
    };
    let local_y = block
        .y
        .checked_sub(tile_start_y)
        .ok_or_else(gdf_state_error)?;
    let stripe_num = local_y
        .checked_add(GDF_TEST_STRIPE_OFF)
        .map(|value| value / GDF_TEST_STRIPE_SIZE)
        .ok_or_else(gdf_state_error)?;
    let stripe_base = stripe_num
        .checked_mul(GDF_TEST_STRIPE_SIZE)
        .and_then(|start| tile_start_y.checked_add(start))
        .ok_or_else(gdf_state_error)?;
    let stripe_start = stripe_base.saturating_sub(GDF_TEST_STRIPE_OFF);
    let stripe_end = stripe_base
        .checked_add(GDF_TEST_STRIPE_SIZE - GDF_TEST_STRIPE_OFF - 1)
        .ok_or_else(gdf_state_error)?;
    let (luma_start_x, luma_end_x, luma_start_y, luma_end_y) = if disable_loopfilters_across_tiles {
        (tile_start_x, tile_end_x, tile_start_y, tile_end_y)
    } else {
        (0, frame_end_x, 0, frame_end_y)
    };
    LoopRestorationPlaneBounds::new(
        PlaneId::Y,
        &LoopRestorationSourceBounds {
            luma_start_x,
            luma_end_x,
            luma_start_y,
            luma_end_y,
            luma_stripe_start_y: stripe_start.max(luma_start_y).min(luma_end_y),
            luma_stripe_end_y: stripe_end.min(luma_end_y),
            subsampling_x: 0,
            subsampling_y: 0,
        },
    )
    .map_err(|_| gdf_state_error())
}

fn gdf_qp_idx(
    base_q_idx: u32,
    bit_depth: BitDepth,
    frame_is_intra: bool,
    pic_qc_idx: Option<u8>,
) -> Result<usize> {
    let qp_base = if frame_is_intra { 85_i32 } else { 110_i32 };
    let qp_diff = i32::try_from(base_q_idx).map_err(|_| gdf_state_error())?
        - qp_base
        - 24 * (i32::from(bit_depth.bits()) - 8);
    let qp_bucket = ((qp_diff - 37) / 25).clamp(0, 2);
    let qc_idx = i32::from(pic_qc_idx.unwrap_or(0));
    usize::try_from(qp_bucket + qc_idx).map_err(|_| gdf_state_error())
}

fn gdf_inter_ref_dst_idx(reference: GdfReferenceContext) -> usize {
    let current = i32::try_from(reference.current_order_hint).unwrap_or(i32::MAX);
    let mut max_dist = 0usize;
    for raw_hint in reference.ref_order_hints.into_iter().flatten() {
        if raw_hint == RESTRICTED_ORDER_HINT {
            continue;
        }
        let hint = i32::try_from(raw_hint).unwrap_or(i32::MAX);
        let dist =
            usize::try_from(get_relative_dist(current, hint).unsigned_abs()).unwrap_or(usize::MAX);
        max_dist = max_dist.max(dist);
    }
    match max_dist {
        1 => 1,
        2 => 2,
        3..=5 => 3,
        6..=10 => 4,
        _ => 5,
    }
}

#[cold]
#[inline(never)]
fn gdf_state_error() -> crate::error::DecodeError {
    crate::error::DecodeHeaderStateError::InvalidGdfFilterState.into()
}

#[cold]
#[inline(never)]
fn gdf_allocation_error() -> crate::error::DecodeError {
    splot_recon::ReconError::WorkspaceAllocationFailed {
        plane: splot_recon::PlaneId::Y,
        context: "GDF filter scratch",
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gdf_stripe_ranges_and_block_grid_runs() {
        assert_eq!(gdf_stripe_end_for_tile(0, 0, 128), Some(56));
        assert_eq!(gdf_stripe_end_for_tile(56, 0, 128), Some(120));
        assert_eq!(gdf_stripe_end_for_tile(120, 0, 128), Some(128));

        let grid = GdfBlockGrid::new(64, 2, 4, vec![0, 1, 1, 0, 1, 0, 1, 1]).unwrap();
        assert_eq!(grid.enabled_run(0, 0, 256), Some(64..192));
        assert_eq!(grid.enabled_run(16, 0, 256), Some(0..64));
        assert_eq!(grid.enabled_run(16, 64, 256), Some(128..256));
        assert!(GdfBlockGrid::new(64, 2, 2, vec![0, 2, 0, 1]).is_none());
    }

    #[test]
    fn gdf_ref_dst_idx_and_qp_mapping() {
        let ref_ctx = |cur, r0, r1| GdfReferenceContext {
            current_order_hint: cur,
            ref_order_hints: [r0, r1],
        };
        assert_eq!(gdf_inter_ref_dst_idx(ref_ctx(10, Some(9), None)), 1);
        assert_eq!(gdf_inter_ref_dst_idx(ref_ctx(10, Some(8), Some(9))), 2);
        assert_eq!(gdf_inter_ref_dst_idx(ref_ctx(10, Some(5), None)), 3);
        assert_eq!(gdf_inter_ref_dst_idx(ref_ctx(10, Some(0), None)), 4);
        assert_eq!(
            gdf_inter_ref_dst_idx(ref_ctx(10, Some(RESTRICTED_ORDER_HINT), None)),
            5
        );
        assert_eq!(gdf_qp_idx(128, BitDepth::Eight, true, Some(1)).unwrap(), 1);
        assert_eq!(gdf_qp_idx(200, BitDepth::Ten, false, Some(2)).unwrap(), 2);
    }
}
