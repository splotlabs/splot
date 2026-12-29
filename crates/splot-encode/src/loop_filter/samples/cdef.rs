// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The squared error of many CDEF strengths (§ 7.18) without a filtered frame.

use core::ops::Range;

use splot_core::headers::frame::FrameHeaderCore;
use splot_core::simd::SimdBackend;
use splot_decode::codec_shared::CodecSample;
use splot_recon::{
    CDEF_PADDED_AREA, CDEF_PADDED_SIDE, CDEF_UNAVAILABLE, CdefErrorBlock, CdefErrorSearch,
    ReconSample, cdef_direction_padded_with, cdef_gather_chroma_pair_with, cdef_gather_rows_with,
};

use super::{Frames, PLANE_IDS, Region, Stage};
use crate::error::{Error, Result};

type Pad = [u16; CDEF_PADDED_AREA];

/// The CDEF units and strengths to measure.
pub(crate) struct CdefMeasure<'a> {
    pub(crate) search: CdefErrorSearch,
    /// The number of strengths of `search`.
    pub(crate) strengths: usize,
    /// Whether CDEF filters each 8x8 block, in raster order.
    pub(crate) blocks: Vec<bool>,
    /// The three plane regions of each 64x64 unit, in raster order.
    pub(crate) regions: &'a [Region],
    /// The 64x64 units of a row.
    pub(crate) cols: usize,
}

/// A plane of the deblocked frame and of the source.
struct PlanePair<'a, T: ReconSample> {
    filtered: Samples<'a, T>,
    source: Samples<'a, T>,
    /// The samples the filter reads, and those to measure: width and height.
    size: [usize; 2],
    shown: [usize; 2],
    /// `log2` of the luma samples per sample: across and down.
    sub: [usize; 2],
}

/// The samples of a plane from its first one on, and their stride.
type Samples<'a, T> = (&'a [T], usize);

/// The columns, then the rows of a block.
type Span = [Range<usize>; 2];

/// Two rows or columns of taps on each side.
const REACH: usize = 2;

impl<T: ReconSample> PlanePair<'_, T> {
    /// The samples of the 8x8 luma block at the 4x4 unit `(row, col)`, and
    /// those its taps may read in `tile`, in 4x4 units.
    fn spans(&self, (row, col): (usize, usize), tile: &Span) -> (Span, Span) {
        let block = [0, 1].map(|axis| {
            let first = ([col, row][axis] * 4) >> self.sub[axis];
            first..self.size[axis].min(first + (8 >> self.sub[axis]))
        });
        let taps = [0, 1].map(|axis| {
            let (block, tile) = (&block[axis], &tile[axis]);
            let start = (tile.start * 4) >> self.sub[axis];
            let end = self.size[axis].min((tile.end * 4) >> self.sub[axis]);
            block.start.saturating_sub(REACH).max(start)..(block.end + REACH).min(end)
        });
        (block, taps)
    }

    /// Whether the block has `side` samples on each axis, all its taps, and
    /// the same window in the source.
    fn is_whole(&self, taps: &Span, side: usize) -> bool {
        let axes = taps.iter().zip(self.shown);
        axes.into_iter()
            .all(|(taps, shown)| taps.len() == side + 2 * REACH && taps.end <= shown)
    }

    /// Lays out the block and its source samples in `pads`.
    fn gather(
        &self,
        backend: SimdBackend,
        (block, taps): (&Span, &Span),
        [pad, source]: &mut [Pad; 2],
    ) -> Option<CdefErrorBlock> {
        let layout = if self.is_whole(taps, 8) {
            CdefErrorBlock::Interior
        } else {
            pad.fill(CDEF_UNAVAILABLE);
            source.fill(CDEF_UNAVAILABLE);
            CdefErrorBlock::Edge
        };
        let shown = [0, 1].map(|axis| block[axis].start..block[axis].end.min(self.shown[axis]));
        let origin = [0, 1].map(|axis| block[axis].start);
        (gather(backend, self.filtered, taps, origin, pad)
            && gather(backend, self.source, &shown, origin, source))
        .then_some(layout)
    }
}

/// Copies the samples of `span` to `pad`, where `origin` has the first place
/// inside the border.
fn gather<T: ReconSample>(
    backend: SimdBackend,
    (samples, stride): Samples<'_, T>,
    [cols, rows]: &Span,
    origin: [usize; 2],
    pad: &mut Pad,
) -> bool {
    let at = (rows.start + REACH - origin[1]) * CDEF_PADDED_SIDE + cols.start + REACH - origin[0];
    let first = rows.start * stride + cols.start;
    let size = (cols.len(), rows.len());
    cols.is_empty()
        || rows.is_empty()
        || cdef_gather_rows_with(backend, samples, stride, pad, (first, at), size)
}

/// The tile, or without `starts` the frame, around the 4x4 unit `at` of `end`.
fn tile_span(starts: Option<&[u32]>, at: usize, end: usize) -> Range<usize> {
    let tiles = starts.into_iter().flat_map(|starts| starts.windows(2));
    let mut tiles = tiles.map(|tile| tile[0] as usize..end.min(tile[1] as usize));
    tiles.find(|tile| tile.contains(&at)).unwrap_or(0..end)
}

impl<T: CodecSample> Frames<'_, T> {
    fn cdef_plane(&self, plane: usize) -> Option<PlanePair<'_, T>> {
        let frame = self.frame(Stage::Deblocked);
        let (filtered, source) = (frame.plane(PLANE_IDS[plane])?, self.source[plane]?);
        let (size, format) = (filtered.storage_size(), frame.info().pixel_format());
        let sub = [format.subsampling_x(), format.subsampling_y()];
        Some(PlanePair {
            filtered: (filtered.samples(), filtered.stride_samples()),
            source: (source.samples(), source.stride_samples()),
            size: [size.width(), size.height()],
            shown: [source.width(), source.height()],
            sub: sub.map(|sub| if plane == 0 { 0 } else { usize::from(sub) }),
        })
    }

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
        let backend = self.backend.ok_or(Error::Unsupported {
            what: "a CDEF search without a SIMD backend",
        })?;
        let (cols, strengths) = (measure.cols, measure.strengths);
        let luma = self
            .cdef_plane(0)
            .filter(|luma| luma.size.iter().all(|size| size % 8 == 0));
        let luma = luma.ok_or_else(outside)?;
        let chroma = self.cdef_plane(1).zip(self.cdef_plane(2));
        let coeff_shift = u32::from(self.info().bit_depth().bits()) - 8;
        let [mi_cols, mi_rows] = luma.size.map(|size| size.div_ceil(4));
        let block_cols = mi_cols.div_ceil(2);
        let tiles = self.tile_starts(core);
        let regions = measure.regions.get(3 * row * cols..3 * (row + 1) * cols);
        let regions = regions.ok_or_else(outside)?;
        let base = self.sse(Stage::Deblocked, regions);
        let mut pads = [[0; CDEF_PADDED_AREA]; 2];
        let mut errors = vec![(0, 0); strengths * cols];
        for unit in (0..cols).filter(|unit| regions[3 * unit].1.3 != 0) {
            let mut changes = [vec![0; strengths], vec![0; strengths]];
            for block_row in 8 * row..(8 * row + 8).min(mi_rows.div_ceil(2)) {
                let filtered = measure.blocks.get(block_row * block_cols..);
                let filtered = filtered.ok_or_else(outside)?;
                let row_tile = tile_span(tiles.0, 2 * block_row, mi_rows);
                for col in (8 * unit..(8 * unit + 8).min(block_cols)).filter(|&col| filtered[col]) {
                    let at = (2 * block_row, 2 * col);
                    let tile = [tile_span(tiles.1, at.1, mi_cols), row_tile.clone()];
                    let planes = (&luma, chroma.as_ref().map(|(u, v)| [u, v]));
                    let search = (&measure.search, coeff_shift);
                    block_changes(
                        backend,
                        planes,
                        (at, &tile),
                        search,
                        &mut pads,
                        &mut changes,
                    )
                    .ok_or_else(outside)?;
                }
            }
            let [y, u, v] = [0, 1, 2].map(|plane| base[3 * unit + plane]);
            for (at, (&luma, &chroma)) in changes[0].iter().zip(&changes[1]).enumerate() {
                errors[at * cols + unit] = (
                    y.saturating_add_signed(luma),
                    (u + v).saturating_add_signed(chroma),
                );
            }
        }
        Ok(errors)
    }
}

/// Adds to `changes`, luma and chroma, what each strength changes in the
/// squared error of the 8x8 luma block at the 4x4 unit `at` and its chroma.
fn block_changes<T: ReconSample>(
    backend: SimdBackend,
    (luma, chroma): (&PlanePair<'_, T>, Option<[&PlanePair<'_, T>; 2]>),
    (at, tile): ((usize, usize), &Span),
    (search, coeff_shift): (&CdefErrorSearch, u32),
    pads: &mut [Pad; 2],
    changes: &mut [Vec<i64>; 2],
) -> Option<()> {
    let (block, taps) = luma.spans(at, tile);
    let layout = luma.gather(backend, (&block, &taps), pads)?;
    let (y_dir, var) = cdef_direction_padded_with(backend, &pads[0], coeff_shift);
    let [luma_changes, chroma_changes] = changes;
    let add = |pads: &[Pad; 2], layout, plane, changes: &mut [i64]| {
        let pads = (&pads[0], &pads[1]);
        let added = search.add_changes_with(backend, pads, layout, (plane, y_dir, var), changes);
        added.then_some(())
    };
    add(pads, layout, 0, luma_changes)?;
    let Some([u, v]) = chroma else {
        return Some(());
    };
    let (block, taps) = u.spans(at, tile);
    if u.sub == [1, 1] && u.is_whole(&taps, 4) {
        for (pad, [(u, stride), (v, _)]) in pads
            .iter_mut()
            .zip([[u.filtered, v.filtered], [u.source, v.source]])
        {
            let first = taps[1].start * stride + taps[0].start;
            cdef_gather_chroma_pair_with(backend, u, v, first, stride, pad).then_some(())?;
        }
        return add(pads, CdefErrorBlock::ChromaPair, 1, chroma_changes);
    }
    for plane in [u, v] {
        let layout = plane.gather(backend, (&block, &taps), pads)?;
        add(pads, layout, 1, chroma_changes)?;
    }
    Some(())
}
