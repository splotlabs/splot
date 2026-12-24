// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The samples behind the GDF choice (§ 7.20.5).

use splot_core::headers::frame::FrameHeaderCore;
use splot_decode::codec_shared::CodecSample;

use super::{Frames, Stage};
use crate::encoder_syntax::{GdfFlags, GdfGrid, gdf_errors_with_recorder};
use crate::error::{Error, Result};
use crate::kernels::gdf;
use crate::loop_filter::coding;

impl<T: CodecSample> Frames<'_, T> {
    /// The luma squared error per unit of `grid` in raster order (one unit
    /// without a grid) without GDF and with the GDF of `core` at `GdfPixScale`
    /// 1 to 4, as [`gdf::scale_sse_simd`] sums them; luma rows follow the unit
    /// that governs their stripe.
    pub(crate) fn gdf_sums(
        &self,
        core: &FrameHeaderCore,
        grid: Option<GdfGrid>,
        flags: GdfFlags<'_>,
    ) -> Result<Vec<[u64; 5]>> {
        let sources = (self.frame(Stage::Deblocked), self.frame(Stage::Filtered));
        let (width, errors) =
            gdf_errors_with_recorder(self.seq, core, sources, flags, Some(self.recorder))
                .map_err(coding("gdf"))?;
        let Some(source) = self.source[0] else {
            return Err(Error::Unsupported {
                what: "a GDF frame without luma",
            });
        };
        let (info, off) = (self.recon.info(), self.frame(Stage::Restored).y());
        let (height, bit_depth) = (info.coded_luma_size().height(), info.bit_depth());
        let range = (12 - u32::from(bit_depth.bits()), bit_depth.max_sample());
        let (stride, size) = (off.stride_samples(), source.visible_size());
        let (block, cols) = grid.map_or((usize::MAX, 1), |grid| (grid.block_size, grid.cols));
        let mut sums = vec![[0u64; 5]; grid.map_or(1, |grid| grid.rows * grid.cols)];
        for y in 0..size.height() {
            let row = match grid {
                Some(grid) => grid.unit_row(core, y, height).map_err(coding("gdf grid"))?,
                None => 0,
            };
            for col in 0..cols {
                let left = col.saturating_mul(block).min(size.width());
                let right = left.saturating_add(block).min(size.width());
                let rows = (
                    off.samples().get(y * stride + left..y * stride + right),
                    errors.get(y * width + left..y * width + right),
                    source.row(y).get(left..right),
                );
                let (Some(off), Some(errors), Some(source)) = rows else {
                    return Err(Error::Unsupported {
                        what: "a GDF row outside the frame",
                    });
                };
                let sums = &mut sums[row * cols + col];
                gdf::scale_sse_simd((off, errors, source), range, sums);
            }
        }
        Ok(sums)
    }
}
