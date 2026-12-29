// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The squared error of many CDEF strengths (§ 7.18) without a filtered frame.

use core::ops::Range;

use splot_core::headers::frame::FrameHeaderCore;
use splot_decode::codec_shared::CodecSample;
use splot_recon::{
    CDEF_PADDED_AREA, CDEF_PADDED_SIDE, CDEF_UNAVAILABLE, PlaneSlice, cdef_direction_padded_with,
    cdef_gather_chroma_pair_with, cdef_gather_rows_with,
};

use super::ccso::luma_clamp;
use super::{FilterFrames, Frames, PLANE_IDS, Region, Stage};
use crate::error::{Error, Result};
use crate::frame::by_depth;
use crate::kernels::cdef::{CdefBlock, CdefSearch};

/// The CDEF strengths and blocks to measure.
pub(crate) struct CdefMeasure<'a> {
    pub(crate) search: CdefSearch,
    /// The number of strengths of `search`.
    pub(crate) strengths: usize,
    /// Whether CDEF filters each 8x8 block, in raster order.
    pub(crate) blocks: Vec<bool>,
    /// The three plane regions of each 64x64 unit, in raster order.
    pub(crate) regions: &'a [Region],
    /// The 64x64 units of a row.
    pub(crate) cols: usize,
}

/// A range of columns, then of rows.
type Span = [Range<usize>; 2];

impl<T: CodecSample> Frames<'_, T> {
    /// Lays out in `block` the samples `span` of `plane` on the deblocked
    /// frame, with the `taps` around them, and of the source. A pair has the
    /// next plane too. `None` when they are not in the frame.
    fn cdef_block(
        &self,
        plane: usize,
        (span, taps): (&Span, &Span),
        block: &mut CdefBlock,
    ) -> Option<()> {
        let backend = self.backend?;
        let frame = self.frame(Stage::Deblocked);
        let planes = |plane: usize| {
            let filtered = frame.plane(PLANE_IDS[plane])?.as_plane_ref();
            Some([filtered, self.source[plane]?])
        };
        let first = planes(plane)?;
        let pads = [&mut block.pad, &mut block.source];
        if block.pair {
            let mut pairs = first.iter().zip(planes(plane + 1)?).zip(pads);
            return pairs
                .all(|((u, v), pad)| {
                    let stride = u.stride_samples();
                    let at = taps[1].start * stride + taps[0].start;
                    cdef_gather_chroma_pair_with(backend, u.samples(), v.samples(), at, stride, pad)
                })
                .then_some(());
        }
        let copy = |plane: PlaneSlice<'_, T>,
                    [x, y]: Span,
                    whole,
                    pad: &mut [u16; CDEF_PADDED_AREA]| {
            let row = y.start + 2 - span[1].start;
            let at = row * CDEF_PADDED_SIDE + x.start + 2 - span[0].start;
            let stride = plane.stride_samples();
            let (from, size) = (y.start * stride + x.start, (x.len(), y.len()));
            if size != (whole, whole) {
                pad.fill(CDEF_UNAVAILABLE);
            }
            size.0 == 0
                || size.1 == 0
                || cdef_gather_rows_with(backend, plane.samples(), stride, pad, (from, at), size)
        };
        let [filtered, source] = first;
        let shown = [source.width(), source.height()];
        let shown = [0, 1].map(|axis| span[axis].start..span[axis].end.min(shown[axis]));
        let [pad, source_pad] = pads;
        (copy(filtered, taps.clone(), CDEF_PADDED_SIDE, pad) && copy(source, shown, 8, source_pad))
            .then_some(())
    }
}

impl FilterFrames<'_> {
    /// The luma and chroma squared error of the units of row `row` of
    /// `measure` after CDEF of the deblocked frame by each strength: those of
    /// all units with the first strength, then with the next.
    pub(crate) fn cdef_errors(
        &self,
        core: &FrameHeaderCore,
        measure: &CdefMeasure<'_>,
        row: usize,
    ) -> Result<Vec<(u64, u64)>> {
        let outside = || Error::Unsupported {
            what: "a CDEF block that is not whole in the frame",
        };
        let (info, cols) = (self.info(), measure.cols);
        let (format, luma) = (info.pixel_format(), info.storage_luma_size());
        let sub = [format.subsampling_x(), format.subsampling_y()].map(usize::from);
        let (size, shown) = ([luma.width(), luma.height()], info.visible_luma_rect());
        let shown = [shown.width(), shown.height()];
        let backend = self
            .backend()
            .filter(|_| size.iter().all(|size| size % 8 == 0));
        let backend = backend.ok_or_else(outside)?;
        let (row_starts, col_starts) = by_depth!(self, frames => frames.tile_starts(core));
        let regions = measure.regions.get(3 * row * cols..3 * (row + 1) * cols);
        let regions = regions.ok_or_else(outside)?;
        let base = self.sse(Stage::Deblocked, regions);
        let mut errors = vec![(0, 0); measure.strengths * cols];
        let mut block = CdefBlock {
            pad: [0; CDEF_PADDED_AREA],
            source: [0; CDEF_PADDED_AREA],
            pair: false,
            rows: 8,
        };
        for unit in (0..cols).filter(|unit| regions[3 * unit].1.3 != 0) {
            let mut changes = vec![[0; 2]; measure.strengths];
            let across = 8 * unit..(8 * unit + 8).min(size[0] / 8);
            let blocks = (8 * row..(8 * row + 8).min(size[1] / 8))
                .flat_map(|row| across.clone().map(move |col| [col, row]))
                .filter(|&[col, row]| measure.blocks[row * (size[0] / 8) + col]);
            for at in blocks {
                let at = at.map(|at| 8 * at);
                let starts = [col_starts, row_starts];
                let tile = [0, 1].map(|axis| luma_clamp(starts[axis], at[axis], size[axis]));
                let mut direction = (0, 0);
                for plane in 0..if format.is_monochrome() { 1 } else { 3 } {
                    let sub = if plane == 0 { [0; 2] } else { sub };
                    let span =
                        [0, 1].map(|axis| at[axis] >> sub[axis]..(at[axis] + 8) >> sub[axis]);
                    let taps = [0, 1].map(|axis| {
                        let (first, last) = tile[axis];
                        let (first, end) = (
                            first as usize >> sub[axis],
                            (last as usize + 1) >> sub[axis],
                        );
                        span[axis].start.saturating_sub(2).max(first)..(span[axis].end + 2).min(end)
                    });
                    block.rows = span[1].len();
                    block.pair = plane == 1
                        && sub == [1, 1]
                        && taps
                            .iter()
                            .zip(shown)
                            .all(|(taps, shown)| taps.len() == 8 && taps.end <= shown.div_ceil(2));
                    by_depth!(self, frames => frames.cdef_block(plane, (&span, &taps), &mut block))
                        .ok_or_else(outside)?;
                    if plane == 0 {
                        let coeff_shift = u32::from(info.bit_depth().bits()) - 8;
                        direction = cdef_direction_padded_with(backend, &block.pad, coeff_shift);
                    }
                    let place = (plane.min(1), direction);
                    measure
                        .search
                        .add_changes(Some(backend), &block, place, &mut changes);
                    if block.pair {
                        break;
                    }
                }
            }
            let [y, u, v] = [0, 1, 2].map(|plane| base[3 * unit + plane]);
            for (at, [luma, chroma]) in changes.into_iter().enumerate() {
                let luma = y.saturating_add_signed(luma);
                errors[at * cols + unit] = (luma, (u + v).saturating_add_signed(chroma));
            }
        }
        Ok(errors)
    }
}
