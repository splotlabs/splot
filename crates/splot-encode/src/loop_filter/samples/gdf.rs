// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The samples behind the GDF choice (§ 7.20.5).

use core::ops::Range;

use splot_core::headers::frame::FrameHeaderCore;
use splot_decode::codec_shared::CodecSample;

use super::{FilterFrames, Frames, Stage};
use crate::encoder_syntax::{GdfFlags, GdfGrid, frame_workspace, gdf_errors};
use crate::error::{Error, Result};
use crate::frame::by_depth;
use crate::intra_frame::map_tiles;
use crate::kernels::{gdf, sse_rows};
use crate::loop_filter::coding;

const OUTSIDE: Error = Error::Unsupported {
    what: "a GDF row outside the frame",
};

/// The `err` of each luma sample, row by row, and the row width.
pub(super) type GdfErrors = (usize, Vec<i16>);

/// The unit of `grid` (`0` without a grid) that governs each piece of the luma
/// row `y`, and the columns of the piece. A row has `width` samples.
fn row_pieces(
    core: &FrameHeaderCore,
    grid: Option<GdfGrid>,
    (y, height): (usize, usize),
    width: usize,
) -> Result<impl Iterator<Item = (usize, Range<usize>)>> {
    let first = match grid {
        Some(grid) => grid.unit_row(core, y, height).map_err(coding("gdf grid"))? * grid.cols,
        None => 0,
    };
    let (block, cols) = grid.map_or((usize::MAX, 1), |grid| (grid.block_size, grid.cols));
    Ok((0..cols).map(move |col| {
        let left = col.saturating_mul(block).min(width);
        let right = left.saturating_add(block).min(width);
        (first + col, left..right)
    }))
}

fn unit_row_buckets(
    core: &FrameHeaderCore,
    grid: Option<GdfGrid>,
    height: usize,
    vis_height: usize,
) -> Result<Vec<Vec<usize>>> {
    let row_count = grid.map_or(1, |grid| grid.rows);
    let mut rows_by_unit_row = vec![Vec::new(); row_count];
    for y in 0..vis_height {
        let unit_row = match grid {
            Some(grid) => grid.unit_row(core, y, height).map_err(coding("gdf grid"))?,
            None => 0,
        };
        if let Some(bucket) = rows_by_unit_row.get_mut(unit_row) {
            bucket.push(y);
        } else {
            return Err(OUTSIDE);
        }
    }
    Ok(rows_by_unit_row)
}

impl FilterFrames<'_> {
    /// Precomputes the baseline (`off`) luma squared error per GDF unit of
    /// `grid` once per frame from [`Stage::Restored`].
    pub(crate) fn gdf_off_sse(
        &self,
        core: &FrameHeaderCore,
        grid: Option<GdfGrid>,
    ) -> Result<Vec<u64>> {
        by_depth!(self, frames => frames.gdf_off_sse(core, grid))
    }

    /// Evaluates GDF scales `1..=4` per unit of `grid` with precomputed
    /// `off_sse`, skipping units with all-zero GDF errors and optionally
    /// parallelizing across unit rows.
    pub(crate) fn gdf_sums_with_off(
        &self,
        core: &FrameHeaderCore,
        grid: Option<GdfGrid>,
        flags: GdfFlags<'_>,
        off_sse: &[u64],
        parallel_rows: bool,
    ) -> Result<(Vec<[u64; 4]>, GdfErrors)> {
        by_depth!(
            self,
            frames => frames.gdf_sums_with_off(core, grid, flags, off_sse, parallel_rows)
        )
    }
}

impl<T: CodecSample> Frames<'_, T> {
    /// Precomputes the baseline (`off`) luma squared error per GDF unit of
    /// `grid` from [`Stage::Restored`].
    pub(crate) fn gdf_off_sse(
        &self,
        core: &FrameHeaderCore,
        grid: Option<GdfGrid>,
    ) -> Result<Vec<u64>> {
        let Some(source) = self.source[0] else {
            return Err(Error::Unsupported {
                what: "a GDF frame without luma",
            });
        };
        let (off, height) = (self.frame(Stage::Restored).y(), self.luma_height());
        let (stride, size) = (off.stride_samples(), source.visible_size());
        let buckets = unit_row_buckets(core, grid, height, size.height())?;
        let (block, cols) = grid.map_or((usize::MAX, 1), |grid| (grid.block_size, grid.cols));
        let unit_count = grid.map_or(1, |grid| grid.rows * grid.cols);
        let mut sums = vec![0u64; unit_count];
        for (unit_row, ys) in buckets.iter().enumerate() {
            if ys.is_empty() {
                continue;
            }
            for col in 0..cols {
                let left = col.saturating_mul(block).min(size.width());
                let right = left.saturating_add(block).min(size.width());
                if left >= right {
                    continue;
                }
                let mut pairs = Vec::with_capacity(ys.len());
                for &y in ys {
                    let off_row = off
                        .samples()
                        .get(y * stride + left..y * stride + right)
                        .ok_or(OUTSIDE)?;
                    let src_row = source.row(y).get(left..right).ok_or(OUTSIDE)?;
                    pairs.push((off_row, src_row));
                }
                sums[unit_row * cols + col] = sse_rows(self.backend, pairs.into_iter());
            }
        }
        Ok(sums)
    }

    /// Evaluates GDF scales `1..=4` per unit of `grid` using precomputed
    /// `off_sse`, skipping zero-error units and optionally parallelizing rows.
    pub(crate) fn gdf_sums_with_off(
        &self,
        core: &FrameHeaderCore,
        grid: Option<GdfGrid>,
        flags: GdfFlags<'_>,
        off_sse: &[u64],
        parallel_rows: bool,
    ) -> Result<(Vec<[u64; 4]>, GdfErrors)> {
        let sources = (self.frame(Stage::Deblocked), self.frame(Stage::Filtered));
        let (width, errors) = gdf_errors(
            self.seq,
            core,
            sources,
            flags,
            Some(self.recorder),
            self.workers,
        )
        .map_err(coding("gdf"))?;
        let Some(source) = self.source[0] else {
            return Err(Error::Unsupported {
                what: "a GDF frame without luma",
            });
        };
        let (off, height) = (self.frame(Stage::Restored).y(), self.luma_height());
        let (stride, size) = (off.stride_samples(), source.visible_size());
        let range = self.gdf_range();
        let buckets = unit_row_buckets(core, grid, height, size.height())?;
        let (block, cols) = grid.map_or((usize::MAX, 1), |grid| (grid.block_size, grid.cols));
        let unit_count = grid.map_or(1, |grid| grid.rows * grid.cols);
        if off_sse.len() != unit_count {
            return Err(OUTSIDE);
        }
        let tasks: Vec<(usize, &[usize])> = buckets
            .iter()
            .enumerate()
            .filter(|(_, ys)| !ys.is_empty())
            .map(|(unit_row, ys)| (unit_row, ys.as_slice()))
            .collect();
        let pool = (parallel_rows && tasks.len() > 1)
            .then_some(self.workers)
            .flatten();
        let row_results = map_tiles(pool, tasks, |(unit_row, ys)| {
            let mut row_sums = vec![[0u64; 4]; cols];
            for col in 0..cols {
                let unit = unit_row * cols + col;
                let left = col.saturating_mul(block).min(size.width());
                let right = left.saturating_add(block).min(size.width());
                if left >= right {
                    continue;
                }
                let mut has_nonzero = false;
                for &y in ys {
                    let err_row = errors
                        .get(y * width + left..y * width + right)
                        .ok_or(OUTSIDE)?;
                    if err_row.iter().any(|&e| e != 0) {
                        has_nonzero = true;
                        break;
                    }
                }
                if !has_nonzero {
                    row_sums[col] = [off_sse[unit]; 4];
                    continue;
                }
                let mut acc = [0u64; 5];
                for &y in ys {
                    let row = y * stride + left..y * stride + right;
                    let erow = y * width + left..y * width + right;
                    let rows = (
                        off.samples().get(row),
                        errors.get(erow),
                        source.row(y).get(left..right),
                    );
                    let (Some(off_row), Some(err_row), Some(src_row)) = rows else {
                        return Err(OUTSIDE);
                    };
                    gdf::scale_sse_simd_with::<T, false>(
                        self.backend,
                        (off_row, err_row, src_row),
                        range,
                        &mut acc,
                    );
                }
                row_sums[col] = [acc[1], acc[2], acc[3], acc[4]];
            }
            Ok((unit_row, row_sums))
        })?;
        let mut sums = vec![[0u64; 4]; unit_count];
        for (unit_row, row_sums) in row_results {
            sums[unit_row * cols..(unit_row + 1) * cols].copy_from_slice(&row_sums);
        }
        Ok((sums, (width, errors)))
    }

    /// The luma squared error per unit of `grid` in raster order (one unit
    /// without a grid) without GDF and with the GDF of `core` at `GdfPixScale`
    /// 1 to 4, as [`gdf::scale_sse_simd_with`] sums them; luma rows follow the unit
    /// that governs their stripe. Returns the errors for [`Self::add_gdf`] too.
    pub(crate) fn gdf_sums(
        &self,
        core: &FrameHeaderCore,
        grid: Option<GdfGrid>,
        flags: GdfFlags<'_>,
    ) -> Result<(Vec<[u64; 5]>, GdfErrors)> {
        let off_sse = self.gdf_off_sse(core, grid)?;
        let (scale_sums, errors) = self.gdf_sums_with_off(core, grid, flags, &off_sse, true)?;
        let combined = off_sse
            .into_iter()
            .zip(scale_sums)
            .map(|(off, [s1, s2, s3, s4])| [off, s1, s2, s3, s4])
            .collect();
        Ok((combined, errors))
    }

    /// Adds the GDF of `gdf_pic_scale_idx` `scale_idx` and the errors of
    /// [`Self::gdf_sums`] to the units of `grid` that `on` enables, or to all
    /// the luma without a grid. Keeps the result as the last frame.
    pub(crate) fn add_gdf(
        &mut self,
        core: &FrameHeaderCore,
        (grid, on): (Option<GdfGrid>, &[u8]),
        (width, errors): &GdfErrors,
        scale_idx: u8,
    ) -> Result<()> {
        let ((shift, max), height) = (self.gdf_range(), self.luma_height());
        let (backend, mut workspace) = frame_workspace(
            self.backend,
            self.frame(Stage::Restored),
            &self.recorder.pool,
        )
        .map_err(coding("gdf"))?;
        if let [Some(luma), ..] = &mut workspace.planes_mut().map_err(coding("gdf"))? {
            let (samples, stride) = luma.prediction_target();
            crate::kernels::encode_simd!(Some(backend), simd => {
                for (y, errors) in errors.chunks_exact(*width).enumerate() {
                    for (unit, columns) in row_pieces(core, grid, (y, height), *width)? {
                        if on.get(unit) == Some(&0) {
                            continue;
                        }
                        let row = y * stride + columns.start..y * stride + columns.end;
                        let samples = samples.get_mut(row).ok_or(OUTSIDE)?;
                        gdf::apply_scale(simd, samples, &errors[columns], scale_idx + 1, (shift, max));
                    }
                }
                Ok::<_, Error>(())
            })?;
        }
        let frame = workspace.freeze(backend).map_err(coding("gdf"))?;
        self.keep(Stage::Restored, frame);
        Ok(())
    }

    fn luma_height(&self) -> usize {
        self.recon.y().storage_size().height()
    }

    /// `12 - BitDepth`, which scales the errors, and the largest sample.
    fn gdf_range(&self) -> (u32, u16) {
        let bit_depth = self.recon.info().bit_depth();
        (12 - u32::from(bit_depth.bits()), bit_depth.max_sample())
    }
}
