// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The samples behind the loop restoration statistics (§ 7.20).

use splot_core::headers::frame::FrameHeaderCore;
use splot_decode::codec_shared::CodecSample;
use splot_recon::{
    LoopRestorationPlaneBounds, LoopRestorationSource, LoopRestorationSourceBounds, PlaneId,
    PlaneSlice, ReconSample, WienerNsChromaLumaWindow, WienerNsChromaScratch,
    wiener_ns_chroma_luma_window_with,
};

use super::{Frames, Stage};
use crate::encoder_syntax::{
    LR_MASK_LOSSLESS_CHROMA, LR_MASK_LOSSLESS_LUMA, LrSampleMask, LrSourceBlock, PcWienerClassMap,
    pc_wiener_cell_classes,
};
use crate::error::{Error, Result};
use crate::kernels::wiener::{
    self, CELL, CellRow, ChromaAccumulator, LumaAccumulator, WienerStats,
};
use crate::loop_filter::coding;

/// Rows and columns the luma and the chroma taps reach.
const LUMA_RADIUS: usize = 4;
const CHROMA_RADIUS: usize = 2;
/// Sides of the window around a cell that the luma and the chroma taps read.
const LUMA_SIDE: usize = CELL + 2 * LUMA_RADIUS;
const CHROMA_SIDE: usize = CELL + 2 * CHROMA_RADIUS;

/// Rows of `width` samples around one block, the reach of the taps past it on
/// every side.
#[derive(Clone, Copy)]
struct Window<'a, T> {
    samples: &'a [T],
    width: usize,
}

impl<'a, T: ReconSample> Window<'a, T> {
    /// The `SIDE` rows around the row of cells at row `y` of the block.
    fn rows<const SIDE: usize>(&self, y: usize) -> [&'a [T]; SIDE] {
        core::array::from_fn(|i| &self.samples[(y + i) * self.width..][..self.width])
    }

    /// The rows of cells of the block with samples that `source` shows, and
    /// the row of the block each starts at.
    fn cell_rows<const SIDE: usize>(
        self,
        block: &LrSourceBlock,
        source: PlaneSlice<'a, T>,
    ) -> impl Iterator<Item = (usize, CellRow<'a, T, SIDE>)> {
        let (rect, visible) = (block.rect, source.visible_size());
        let columns = visible.width().saturating_sub(rect.x());
        let rows = visible.height().saturating_sub(rect.y());
        let stride = source.stride_samples();
        let (columns, rows) = (columns.min(rect.width()), rows.min(rect.height()));
        (0..rows).step_by(CELL).map(move |y| {
            let samples = &source.samples()[(rect.y() + y) * stride + rect.x()..];
            let rem = rows - y;
            let row = CellRow {
                window: self.rows(y),
                source: core::array::from_fn(|i| &samples[i.min(rem - 1) * stride..]),
                visible: (columns, rem),
            };
            (y, row)
        })
    }
}

fn expand_bru_blocks<'a>(
    blocks: &'a [LrSourceBlock],
    mask: Option<&LrSampleMask>,
    sub: (usize, usize),
    scratch: &'a mut Vec<LrSourceBlock>,
) -> &'a [LrSourceBlock] {
    let Some(mask) = mask else {
        return blocks;
    };
    scratch.clear();
    scratch.reserve(blocks.len());
    for &block in blocks {
        mask.active_bru_blocks(block, sub, scratch);
    }
    scratch.as_slice()
}

fn lossless_cell_masks(
    mask: Option<&LrSampleMask>,
    plane_bit: u8,
    (x0, y0): (usize, usize),
    columns: usize,
    (sub_x, sub_y): (usize, usize),
    out: &mut Vec<u16>,
) -> bool {
    let Some(mask) = mask.filter(|m| m.has_lossless(plane_bit)) else {
        return false;
    };
    out.clear();
    for cx in (0..columns).step_by(CELL) {
        let mut cell = 0u16;
        if sub_x == 0 && sub_y == 0 && ((x0 + cx) | y0).trailing_zeros() >= 2 {
            if !mask.is_lossless(y0 >> 2, (x0 + cx) >> 2, plane_bit) {
                cell = u16::MAX;
            }
        } else {
            for dy in 0..CELL {
                let mi_row = ((y0 + dy) << sub_y) >> 2;
                for dx in 0..CELL {
                    let mi_col = ((x0 + cx + dx) << sub_x) >> 2;
                    if !mask.is_lossless(mi_row, mi_col, plane_bit) {
                        cell |= 1u16 << (dy * CELL + dx);
                    }
                }
            }
        }
        out.push(cell);
    }
    true
}

impl<T: CodecSample> Frames<'_, T> {
    /// The § 7.20.4 PC-Wiener class of each luma cell in the restoration of
    /// the frame `core`.
    pub(crate) fn pc_wiener_classes(&self, core: &FrameHeaderCore) -> Result<PcWienerClassMap> {
        let sources = (self.frame(Stage::Deblocked), self.frame(Stage::Filtered));
        pc_wiener_cell_classes(self.seq, core, self.recorder, sources)
            .map_err(coding("PC-Wiener classes"))
    }

    /// Adds the visible samples of the luma `blocks` of a restoration unit, from the
    /// § 7.20.2 source samples, to the accumulator of the class that `class`
    /// gives the cell at their `(x, y)`, excluding inactive `BRU` and lossless
    /// cells described by `mask`.
    pub(crate) fn add_luma_unit_masked(
        &self,
        blocks: &[LrSourceBlock],
        mask: Option<&LrSampleMask>,
        class: &dyn Fn(usize, usize) -> Option<u8>,
        accumulators: &mut [LumaAccumulator],
    ) -> Result<()> {
        let source = self.source_plane(0)?;
        let (mut buffer, mut classes, mut cell_masks) = (Vec::new(), Vec::new(), Vec::new());
        let mut active_blocks = Vec::new();
        let blocks = expand_bru_blocks(blocks, mask, (0, 0), &mut active_blocks);
        for block in blocks {
            let window = self.window((PlaneId::Y, block), LUMA_RADIUS, &mut buffer)?;
            for (y, row) in window.cell_rows::<LUMA_SIDE>(block, source) {
                let has_lossless = lossless_cell_masks(
                    mask,
                    LR_MASK_LOSSLESS_LUMA,
                    (block.rect.x(), block.rect.y() + y),
                    row.visible.0,
                    (0, 0),
                    &mut cell_masks,
                );
                if has_lossless && cell_masks.iter().all(|&m| m == 0) {
                    continue;
                }
                classes.clear();
                for (i, x) in (0..row.visible.0).step_by(CELL).enumerate() {
                    if has_lossless && cell_masks[i] == 0 {
                        classes.push(0);
                        continue;
                    }
                    let class = class(block.rect.x() + x, block.rect.y() + y);
                    classes.push(class.ok_or(Error::Unsupported {
                        what: "a luma sample without a PC-Wiener class",
                    })?);
                }
                if has_lossless {
                    wiener::add_luma_masked(
                        &row,
                        &classes,
                        Some(cell_masks.as_slice()),
                        accumulators,
                    );
                } else {
                    wiener::add_luma(&row, &classes, accumulators);
                }
            }
        }
        Ok(())
    }

    /// The normal equations of the U and of the V unit that filter `blocks`,
    /// on their visible samples, from the § 7.20.2 source samples and the
    /// § 7.20.3 luma samples of their positions, which both share, excluding
    /// inactive `BRU` and lossless cells described by `mask`. A plane that
    /// `planes` leaves out gets none.
    pub(crate) fn chroma_unit_stats_masked(
        &self,
        blocks: &[LrSourceBlock],
        mask: Option<&LrSampleMask>,
        planes: [bool; 2],
    ) -> Result<[WienerStats; 2]> {
        let sources = [self.source_plane(1)?, self.source_plane(2)?];
        let format = self.recon.info().pixel_format();
        let sub = (
            usize::from(format.subsampling_x()),
            usize::from(format.subsampling_y()),
        );
        let mut active_blocks = Vec::new();
        let blocks = expand_bru_blocks(blocks, mask, sub, &mut active_blocks);
        let mut accumulators =
            core::array::from_fn::<_, 2, _>(|_| ChromaAccumulator::new(self.backend));
        if !planes[0] && !planes[1] {
            return Ok(accumulators.map(|mut accumulator| accumulator.take()));
        }
        let [mut luma_rows, mut u_rows, mut v_rows] = [const { Vec::new() }; 3];
        let mut scratch = WienerNsChromaScratch::default();
        let mut cell_masks = Vec::new();
        for block in blocks {
            let chroma = [
                planes[0]
                    .then(|| self.window((PlaneId::U, block), CHROMA_RADIUS, &mut u_rows))
                    .transpose()?,
                planes[1]
                    .then(|| self.window((PlaneId::V, block), CHROMA_RADIUS, &mut v_rows))
                    .transpose()?,
            ];
            let luma = self.chroma_luma(block, (&mut luma_rows, &mut scratch))?;
            for (plane, window) in chroma.iter().enumerate() {
                let Some(window) = window else {
                    continue;
                };
                for (y, row) in window.cell_rows::<CHROMA_SIDE>(block, sources[plane]) {
                    let has_lossless = lossless_cell_masks(
                        mask,
                        LR_MASK_LOSSLESS_CHROMA,
                        (block.rect.x(), block.rect.y() + y),
                        row.visible.0,
                        sub,
                        &mut cell_masks,
                    );
                    if has_lossless && cell_masks.iter().all(|&m| m == 0) {
                        continue;
                    }
                    if has_lossless {
                        wiener::add_chroma_masked(
                            &row,
                            luma.rows(y),
                            Some(cell_masks.as_slice()),
                            &mut accumulators[plane],
                        );
                    } else {
                        wiener::add_chroma(&row, luma.rows(y), &mut accumulators[plane]);
                    }
                }
            }
        }
        Ok(accumulators.map(|mut accumulator| accumulator.take()))
    }

    /// The view of source plane `plane`.
    fn source_plane(&self, plane: usize) -> Result<PlaneSlice<'_, T>> {
        self.source[plane].ok_or(Error::Unsupported {
            what: "restoration of a plane the source does not have",
        })
    }

    /// The § 7.20.2 source samples of `plane` around `block`, kept in `buffer`.
    fn window<'b>(
        &self,
        (plane, block): (PlaneId, &LrSourceBlock),
        radius: usize,
        buffer: &'b mut Vec<T>,
    ) -> Result<Window<'b, T>> {
        let rect = block.rect;
        let (width, height) = (
            rect.width().next_multiple_of(CELL),
            rect.height().next_multiple_of(CELL),
        );
        self.source_window(
            (plane, &block.bounds),
            (rect.x(), rect.y(), width, height),
            (radius, radius),
            buffer,
        )?;
        Ok(Window {
            samples: buffer,
            width: width + 2 * radius,
        })
    }

    /// Writes to `out` the § 7.20.2 source rows of `plane` with `bounds` over
    /// the `width x height` samples at `(x, y)` of the plane and `(radius_x,
    /// radius_y)` samples past them on each side, row after row: the row of
    /// each position from the frame § 7.20.2 selects, its columns clipped to
    /// `LumaStartX..=LumaEndX`.
    fn source_window(
        &self,
        (plane, bounds): (PlaneId, &LoopRestorationSourceBounds),
        (x, y, width, height): (usize, usize, usize, usize),
        (radius_x, radius_y): (usize, usize),
        out: &mut Vec<T>,
    ) -> Result<()> {
        let outside = || Error::Unsupported {
            what: "a restoration source row outside the frame",
        };
        let resolved =
            LoopRestorationPlaneBounds::new(plane, bounds).map_err(coding("restoration source"))?;
        let (left, right) = (
            resolved.sample(isize::MIN, 0).x,
            resolved.sample(isize::MAX, 0).x,
        );
        let row_len = width + 2 * radius_x;
        let start = x as isize - radius_x as isize;
        let pre = (left as isize - start).clamp(0, row_len as isize) as usize;
        let first = start + pre as isize;
        let mid = ((start + row_len as isize).min(right as isize + 1) - first).max(0) as usize;
        let post = row_len - pre - mid;
        let [curr, cdef] = [Stage::Deblocked, Stage::Filtered].map(|stage| self.frame(stage));
        let (curr, cdef) = (
            curr.plane(plane).ok_or_else(outside)?,
            cdef.plane(plane).ok_or_else(outside)?,
        );
        out.clear();
        out.reserve(row_len * (height + 2 * radius_y));
        for k in 0..height + 2 * radius_y {
            let at = resolved.sample(0, (y + k) as isize - radius_y as isize);
            let frame = match at.source {
                LoopRestorationSource::CurrFrame => curr,
                LoopRestorationSource::CdefFrame => cdef,
            };
            let row = frame
                .samples()
                .get(at.y * frame.stride_samples()..)
                .and_then(|row| row.get(..=right))
                .ok_or_else(outside)?;
            let middle = row
                .get(first as usize..first as usize + mid)
                .ok_or_else(outside)?;
            out.extend(core::iter::repeat_n(row[left], pre));
            out.extend_from_slice(middle);
            out.extend(core::iter::repeat_n(row[right], post));
        }
        Ok(())
    }

    /// The § 7.20.3 `get_luma_sample` values around the chroma `block`, which
    /// the decoder keeps in `u16` at either sample type, as a [`Window`] of the
    /// shape of its chroma source samples; the luma source rows go to `buffer`
    /// and the values stay in `scratch`.
    fn chroma_luma<'s>(
        &self,
        block: &LrSourceBlock,
        (buffer, scratch): (&mut Vec<T>, &'s mut WienerNsChromaScratch),
    ) -> Result<Window<'s, u16>> {
        let info = self.recon.info();
        let format = info.pixel_format();
        let (sub_x, sub_y) = (format.subsampling_x(), format.subsampling_y());
        let rect = block.rect;
        let (req_w, req_h) = (
            rect.width().next_multiple_of(CELL),
            rect.height().next_multiple_of(CELL),
        );
        self.source_window(
            (PlaneId::Y, &block.bounds),
            (
                rect.x() << sub_x,
                rect.y() << sub_y,
                req_w << sub_x,
                req_h << sub_y,
            ),
            (CHROMA_RADIUS << sub_x, CHROMA_RADIUS << sub_y),
            buffer,
        )?;
        let width = req_w + 2 * CHROMA_RADIUS;
        let luma_rows: Vec<&[T]> = buffer.chunks_exact(width << sub_x).collect();
        let window = WienerNsChromaLumaWindow {
            x: rect.x(),
            y: rect.y(),
            width: req_w,
            height: req_h,
            bit_depth: info.bit_depth(),
            subsampling_x: sub_x,
            subsampling_y: sub_y,
            luma_start_x: block.bounds.luma_start_x,
            luma_end_x: block.bounds.luma_end_x,
            mi_rows: info.storage_luma_size().height().div_ceil(4),
            cfl_ds_filter_index: self.seq.intra.cfl_ds_filter_index,
        };
        let backend = self.backend.ok_or(Error::Unsupported {
            what: "SIMD backend",
        })?;
        let samples = wiener_ns_chroma_luma_window_with(backend, &window, &luma_rows, scratch)
            .map_err(coding("restoration luma"))?;
        Ok(Window { samples, width })
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{CaseSpec, build_case, make_filter_frames};
    use super::*;
    use crate::encoder_syntax::{LrLayout, LrUnit};
    use crate::kernels::wiener::LumaAccumulator;
    use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc};

    #[test]
    fn bru_and_lossless_mask_excludes_inactive_and_lossless_cells() {
        use splot_core::headers::frame::{FrameRestorationType, LrParams, LrPlaneParams};

        let mut case = build_case(&CaseSpec {
            width: 128,
            height: 128,
            bit_depth: BitDepthIdc::Eight,
            chroma: ChromaFormatIdc::Yuv420,
            tiled: false,
            across: true,
            bru: true,
            sub_pu: false,
            lossless: true,
        });
        case.seq.filter.enable_restoration = true;
        case.core.lr_params = Some(LrParams {
            uses_lr: true,
            loop_restoration_size: [64, 32, 32],
            planes: splot_core::tile::InlineVec::from_iter_checked([
                LrPlaneParams {
                    restoration_type: FrameRestorationType::WienerNonsep,
                    ..LrPlaneParams::default()
                },
                LrPlaneParams {
                    restoration_type: FrameRestorationType::WienerNonsep,
                    ..LrPlaneParams::default()
                },
                LrPlaneParams {
                    restoration_type: FrameRestorationType::WienerNonsep,
                    ..LrPlaneParams::default()
                },
            ])
            .unwrap(),
        });
        let mask = case
            .recorder
            .lr_sample_mask(&case.seq, &case.core)
            .unwrap()
            .unwrap();
        let mut frames = make_filter_frames(&case);
        frames
            .advance(
                (Stage::Recon, Stage::Deblocked),
                &case.core,
                (&[], &[], None),
                &[],
            )
            .unwrap();
        frames
            .advance(
                (Stage::Deblocked, Stage::Filtered),
                &case.core,
                (&[], &[], None),
                &[],
            )
            .unwrap();

        let layout = LrLayout::new(&case.seq, &case.core, 0).unwrap();
        let info = frames.info();
        let y_blocks = layout
            .unit_sources(
                LrUnit {
                    tile: 0,
                    plane: 0,
                    row: 0,
                    col: 0,
                },
                info,
            )
            .unwrap();
        let mut acc_unmasked = [LumaAccumulator::new(frames.backend())];
        let mut acc_masked = [LumaAccumulator::new(frames.backend())];
        frames
            .add_luma_unit_masked(&y_blocks, None, &|_, _| Some(0), &mut acc_unmasked)
            .unwrap();
        frames
            .add_luma_unit_masked(&y_blocks, Some(&mask), &|_, _| Some(0), &mut acc_masked)
            .unwrap();
        assert_eq!(acc_unmasked[0].take().samples, 64 * 56);
        assert_eq!(acc_masked[0].take().samples, 64 * 56 - 16 * 16);

        let y_inactive = layout
            .unit_sources(
                LrUnit {
                    tile: 0,
                    plane: 0,
                    row: 0,
                    col: 1,
                },
                info,
            )
            .unwrap();
        let mut acc_inactive = [LumaAccumulator::new(frames.backend())];
        frames
            .add_luma_unit_masked(&y_inactive, Some(&mask), &|_, _| Some(0), &mut acc_inactive)
            .unwrap();
        assert_eq!(acc_inactive[0].take().samples, 0);

        let uv_blocks = layout
            .unit_sources(
                LrUnit {
                    tile: 0,
                    plane: 1,
                    row: 0,
                    col: 0,
                },
                info,
            )
            .unwrap();
        let uv_unmasked = frames
            .chroma_unit_stats_masked(&uv_blocks, None, [true, false])
            .unwrap();
        let uv_masked = frames
            .chroma_unit_stats_masked(&uv_blocks, Some(&mask), [true, false])
            .unwrap();
        assert_eq!(uv_unmasked[0].samples, 32 * 28);
        assert_eq!(uv_masked[0].samples, 32 * 28 - 16 * 8);
    }
}
