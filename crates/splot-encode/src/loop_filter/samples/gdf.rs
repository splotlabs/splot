// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The samples behind the GDF choice (§ 7.20.5).

use core::ops::Range;

use splot_core::headers::frame::FrameHeaderCore;
use splot_decode::codec_shared::CodecSample;
use splot_recon::math::round2_signed_i32;

use super::{Frames, Stage};
use crate::encoder_syntax::{GdfFlags, GdfGrid, frame_workspace, gdf_errors};
use crate::error::{Error, Result};
use crate::kernels::gdf;
use crate::loop_filter::coding;

const OUTSIDE: Error = Error::Unsupported {
    what: "a GDF row outside the frame",
};

/// The `err` of each luma sample, row by row, and the row width.
pub(crate) type GdfErrors = (usize, Vec<i16>);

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

impl<T: CodecSample> Frames<'_, T> {
    /// The luma squared error per unit of `grid` in raster order (one unit
    /// without a grid) without GDF and with the GDF of `core` at `GdfPixScale`
    /// 1 to 4, as [`gdf::scale_sse_simd`] sums them; luma rows follow the unit
    /// that governs their stripe. Returns the errors for [`Self::add_gdf`] too.
    pub(crate) fn gdf_sums(
        &self,
        core: &FrameHeaderCore,
        grid: Option<GdfGrid>,
        flags: GdfFlags<'_>,
    ) -> Result<(Vec<[u64; 5]>, GdfErrors)> {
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
        let mut sums = vec![[0u64; 5]; grid.map_or(1, |grid| grid.rows * grid.cols)];
        for y in 0..size.height() {
            for (unit, columns) in row_pieces(core, grid, (y, height), size.width())? {
                let row = |stride: usize| y * stride + columns.start..y * stride + columns.end;
                let rows = (
                    off.samples().get(row(stride)),
                    errors.get(row(width)),
                    source.row(y).get(columns.clone()),
                );
                let (Some(off), Some(errors), Some(source)) = rows else {
                    return Err(OUTSIDE);
                };
                gdf::scale_sse_simd(self.backend, (off, errors, source), range, &mut sums[unit]);
            }
        }
        Ok((sums, (width, errors)))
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
        let (backend, mut workspace) =
            frame_workspace(self.frame(Stage::Restored), &self.recorder.pool)
                .map_err(coding("gdf"))?;
        if let [Some(luma), ..] = &mut workspace.planes_mut().map_err(coding("gdf"))? {
            let (samples, stride) = luma.prediction_target();
            for (y, errors) in errors.chunks_exact(*width).enumerate() {
                for (unit, columns) in row_pieces(core, grid, (y, height), *width)? {
                    if on.get(unit) == Some(&0) {
                        continue;
                    }
                    let row = y * stride + columns.start..y * stride + columns.end;
                    let samples = samples.get_mut(row).ok_or(OUTSIDE)?;
                    for (sample, &error) in samples.iter_mut().zip(&errors[columns]) {
                        let error = i32::from(error) * (i32::from(scale_idx) + 1);
                        let value = i32::from(sample.to_u16()) + round2_signed_i32(error, shift);
                        *sample = T::try_from_u16(value.clamp(0, i32::from(max)) as u16)
                            .map_err(coding("gdf"))?;
                    }
                }
            }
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
