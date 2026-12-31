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
    /// Frame `CdefDamping` values (`3..=6`) to evaluate jointly.
    pub(crate) dampings: &'a [i32],
    /// 3-bit per-8x8-block masks from `FilterRecorder::cdef_block_mask`.
    pub(crate) block_masks: &'a [u8],
    /// Whether skipped blocks are filtered when `split_skip` is false.
    pub(crate) on_skip: bool,
    /// Whether to separate skipped-block deltas into the second output buffer.
    pub(crate) split_skip: bool,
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

/// Per-unit `(luma_sse, chroma_sse)` squared errors for one row of 64x64 units.
pub(crate) type CdefUnitErrors = Vec<(u64, u64)>;

impl FilterFrames<'_> {
    /// Multi-damping, split-skip CDEF unit squared errors for row `row`.
    /// Returns `(coded, skip)` buffers indexed
    /// `((damping_idx * strengths + strength_idx) * cols + unit)`.
    pub(crate) fn cdef_errors(
        &self,
        core: &FrameHeaderCore,
        measure: &CdefMeasure<'_>,
        row: usize,
    ) -> Result<(CdefUnitErrors, CdefUnitErrors)> {
        let (search, strengths) = (&measure.search, measure.strengths);
        let (dampings, block_masks, on_skip, split_skip) = (
            measure.dampings,
            measure.block_masks,
            measure.on_skip,
            measure.split_skip,
        );
        let (regions, cols) = (measure.regions, measure.cols);
        let outside = || Error::Unsupported {
            what: "a CDEF block that is not whole in the frame",
        };
        let info = self.info();
        let (format, luma) = (info.pixel_format(), info.storage_luma_size());
        let sub = [format.subsampling_x(), format.subsampling_y()].map(usize::from);
        let (size, shown) = ([luma.width(), luma.height()], info.visible_luma_rect());
        let shown = [shown.width(), shown.height()];
        let backend = self
            .backend()
            .filter(|_| size.iter().all(|size| size % 8 == 0));
        let backend = backend.ok_or_else(outside)?;
        let (row_starts, col_starts) = by_depth!(self, frames => frames.tile_starts(core));
        let regions = regions.get(3 * row * cols..3 * (row + 1) * cols);
        let regions = regions.ok_or_else(outside)?;
        let base = self.sse(Stage::Deblocked, regions);
        let total = dampings.len() * strengths;
        let mut coded = vec![(0, 0); total * cols];
        let mut skip = if split_skip {
            vec![(0, 0); total * cols]
        } else {
            Vec::new()
        };
        let mut block = CdefBlock {
            pad: [0; CDEF_PADDED_AREA],
            source: [0; CDEF_PADDED_AREA],
            pair: false,
            rows: 8,
        };
        let b_cols = size[0] / 8;
        let mut coded_changes = vec![[0; 2]; total];
        let mut skip_changes = if split_skip {
            vec![[0; 2]; total]
        } else {
            Vec::new()
        };
        for unit in (0..cols).filter(|unit| regions[3 * unit].1.3 != 0) {
            coded_changes.fill([0; 2]);
            if split_skip {
                skip_changes.fill([0; 2]);
            }
            let across = 8 * unit..(8 * unit + 8).min(b_cols);
            let blocks = (8 * row..(8 * row + 8).min(size[1] / 8))
                .flat_map(|row| across.clone().map(move |col| [col, row]));
            for [col, b_row] in blocks {
                let mask = block_masks.get(b_row * b_cols + col).copied().unwrap_or(0);
                let is_skipped = mask & 0x04 != 0;
                if mask & 0x01 == 0 || (!on_skip && !split_skip && is_skipped) {
                    continue;
                }
                let changes = if split_skip && is_skipped {
                    &mut skip_changes
                } else {
                    &mut coded_changes
                };
                let at = [col * 8, b_row * 8];
                let starts = [col_starts, row_starts];
                let tile = [0, 1].map(|axis| luma_clamp(starts[axis], at[axis], size[axis]));
                let mut direction = (0, 0);
                for plane in 0..if format.is_monochrome() { 1 } else { 3 } {
                    if plane > 0 && (mask & 0x02 == 0) {
                        break;
                    }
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
                    search.add_changes_dampings(Some(backend), &block, place, dampings, changes);
                    if block.pair {
                        break;
                    }
                }
            }
            let [y, u, v] = [0, 1, 2].map(|plane| base[3 * unit + plane]);
            for at in 0..total {
                let [cl, cc] = coded_changes[at];
                coded[at * cols + unit] = (
                    y.saturating_add_signed(cl),
                    (u + v).saturating_add_signed(cc),
                );
                if split_skip {
                    let [sl, sc] = skip_changes[at];
                    skip[at * cols + unit] = (
                        y.saturating_add_signed(cl + sl),
                        (u + v).saturating_add_signed(cc + sc),
                    );
                }
            }
        }
        Ok((coded, skip))
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{CaseSpec, build_case, make_filter_frames, run_full_frame_sse};
    use super::*;
    use crate::encoder_syntax::cdef_unit_grid;
    use splot_core::headers::frame::{CdefParams, CdefStrengthSet, CdefStrengthSets};
    use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc};
    use splot_recon::{CDEF_UV_DIR, CdefStrengths};

    #[test]
    fn cdef_errors_dampings_matches_apply_loop_filters_exact_sse() {
        let cases = [
            CaseSpec {
                width: 130,
                height: 66,
                bit_depth: BitDepthIdc::Eight,
                chroma: ChromaFormatIdc::Yuv420,
                tiled: true,
                across: true,
                bru: false,
                sub_pu: false,
                lossless: true,
            },
            CaseSpec {
                width: 64,
                height: 64,
                bit_depth: BitDepthIdc::Ten,
                chroma: ChromaFormatIdc::Yuv422,
                tiled: false,
                across: false,
                bru: false,
                sub_pu: false,
                lossless: true,
            },
            CaseSpec {
                width: 192,
                height: 192,
                bit_depth: BitDepthIdc::Eight,
                chroma: ChromaFormatIdc::Yuv444,
                tiled: false,
                across: false,
                bru: true,
                sub_pu: false,
                lossless: false,
            },
            CaseSpec {
                width: 64,
                height: 64,
                bit_depth: BitDepthIdc::Eight,
                chroma: ChromaFormatIdc::Monochrome,
                tiled: false,
                across: false,
                bru: false,
                sub_pu: false,
                lossless: false,
            },
        ];
        let pairs = [(0u8, 0u8), (4, 0), (0, 2), (6, 2), (15, 4)];
        let dampings = [3i32, 4, 5, 6];
        for (idx, spec) in cases.iter().enumerate() {
            let case = build_case(spec);
            let frames = make_filter_frames(&case);
            let info = frames.info();
            let fmt = info.pixel_format();
            let luma = info.storage_luma_size();
            let mi_size = (luma.height() / 4, luma.width() / 4);
            let (rows, cols) = cdef_unit_grid(mi_size);
            let masks = case
                .recorder
                .cdef_block_mask(&case.seq, &case.core, mi_size)
                .unwrap();
            let chroma_sub = (64 >> fmt.subsampling_x(), 64 >> fmt.subsampling_y());
            let regions: Vec<Region> = (0..rows * cols)
                .flat_map(|unit| {
                    let (ur, uc) = (unit / cols, unit % cols);
                    (0..3).map(move |plane| {
                        let (w, h) = if plane == 0 { (64, 64) } else { chroma_sub };
                        (plane, (uc * w, ur * h, w, h))
                    })
                })
                .collect();
            let strengths: Vec<CdefStrengths> = pairs
                .iter()
                .map(|&(pri, sec)| CdefStrengths {
                    y_pri: i32::from(pri),
                    y_sec: i32::from(sec),
                    uv_pri: i32::from(pri),
                    uv_sec: i32::from(sec),
                    damping: 5,
                    coeff_shift: u32::from(info.bit_depth().bits()) - 8,
                    uv_dir: CDEF_UV_DIR[usize::from(fmt.subsampling_x())]
                        [usize::from(fmt.subsampling_y())],
                })
                .collect();
            let mut all_coded = Vec::new();
            let mut all_skip = Vec::new();
            let run_measure = |on_skip, split_skip| {
                let measure = CdefMeasure {
                    search: CdefSearch::new(&strengths),
                    strengths: strengths.len(),
                    dampings: &dampings,
                    block_masks: &masks,
                    on_skip,
                    split_skip,
                    regions: &regions,
                    cols,
                };
                (0..rows)
                    .map(|r| frames.cdef_errors(&case.core, &measure, r))
                    .collect::<Result<Vec<_>>>()
                    .unwrap()
            };
            let split_rows = run_measure(true, true);
            let coded_only_rows = run_measure(false, false);
            let all_on_rows = run_measure(true, false);
            for ((r, (coded, skip)), ((coded_only, _), (all_on, _))) in split_rows
                .into_iter()
                .enumerate()
                .zip(coded_only_rows.into_iter().zip(all_on_rows))
            {
                assert_eq!(coded, coded_only, "case {idx} row {r}");
                assert_eq!(skip, all_on, "case {idx} row {r}");
                all_coded.push(coded);
                all_skip.push(skip);
            }
            let cdef_indices: Vec<Option<usize>> = if spec.bru {
                (0..rows * cols)
                    .map(|u| {
                        let (ur, uc) = (u / cols, u % cols);
                        (uc == 0 && ur == 0).then_some(0)
                    })
                    .collect()
            } else {
                vec![Some(0); rows * cols]
            };
            let has_chroma = fmt != splot_recon::PixelFormat::Monochrome;
            for (d_idx, &damping) in dampings.iter().enumerate() {
                for (s_idx, &(pri, sec)) in pairs.iter().enumerate() {
                    let (uv_pri, uv_sec) = if has_chroma { (pri, sec) } else { (0, 0) };
                    let set = CdefStrengthSet {
                        y_pri_strength: pri,
                        y_sec_strength: sec,
                        uv_pri_strength: uv_pri,
                        uv_sec_strength: uv_sec,
                    };
                    for (on_skip, rows_buf) in [(false, &all_coded), (true, &all_skip)] {
                        let mut oracle_core = case.core.clone();
                        oracle_core.cdef_params = Some(CdefParams {
                            cdef_frame_enable: true,
                            cdef_damping: Some(damping as u8),
                            cdef_strengths: Some(1),
                            cdef_on_skip_txfm_frame_enable: Some(on_skip),
                            strengths: CdefStrengthSets::from_slice(&[set]).unwrap(),
                        });
                        let expected_totals =
                            run_full_frame_sse(&case, &oracle_core, &cdef_indices);
                        let mut got_y = 0u64;
                        let mut got_uv = 0u64;
                        for (r, row_vals) in rows_buf.iter().enumerate() {
                            for c in 0..cols {
                                let (ly, lc) =
                                    row_vals[(d_idx * strengths.len() + s_idx) * cols + c];
                                got_y += ly;
                                got_uv += lc;
                            }
                            let _ = r;
                        }
                        assert_eq!(
                            (got_y, got_uv),
                            (expected_totals[0], expected_totals[1] + expected_totals[2]),
                            "case {idx} d={damping} ({pri},{sec}) on_skip={on_skip}"
                        );
                    }
                }
            }
        }
    }
}
