// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The samples behind the CCSO statistics (§ 7.19).

use core::ops::Range;

use splot_core::headers::frame::{FrameHeaderCore, ccso_quant_step};
use splot_decode::codec_shared::CodecSample;
use splot_recon::PlaneId;

use super::{Frames, Stage, UnitRow};
use crate::encoder_syntax::{CcsoGrid, ccso_taps};
use crate::error::{Error, Result};
use crate::kernels::ccso::{BO_BANDS, CcsoAccumulator, CcsoRow, chroma_tap};
use crate::loop_filter::coding;

impl<T: CodecSample> Frames<'_, T> {
    /// The statistics of row `row` of the CCSO units of `grid`, indexed
    /// `(plane * ladder.len() + candidate) * grid.cols + unit column`, and with
    /// `collect_bands` the 64-band statistics of each plane at `plane * grid.cols
    /// + unit column`. Skips `BRU_INACTIVE` and `BRU_SUPPORT` superblocks.
    pub(crate) fn ccso_stats(
        &self,
        core: &FrameHeaderCore,
        (grid, row): (CcsoGrid, usize),
        (planes, collect_bands): (usize, bool),
        ladder: &[(u8, u8, u8)],
    ) -> Result<UnitRow> {
        let missing = || Error::Unsupported {
            what: "a CCSO plane the frame does not have",
        };
        let luma = self
            .frame(Stage::Deblocked)
            .plane(PlaneId::Y)
            .ok_or_else(missing)?;
        let (luma_width, luma_height) = (luma.storage_size().width(), luma.storage_size().height());
        let luma_stride = luma.stride_samples();
        let filtered = self.frame(Stage::Filtered);
        let format = filtered.info().pixel_format();
        let band_shift = u32::from(filtered.bit_depth().bits()) - 3;
        let taps: Vec<[(isize, isize); 2]> = ladder
            .iter()
            .map(|&(ext_filter, ..)| ccso_taps(ext_filter))
            .collect::<core::result::Result<_, _>>()
            .map_err(coding("ccso taps"))?;
        let bru_modes = self
            .recorder
            .bru_active_superblocks(self.seq, core)
            .map_err(coding("bru modes"))?;
        let unit_luma = 1usize << grid.luma_size_log2;
        let bru_sb = bru_modes.as_ref().map(|&(sb, ..)| sb);
        let mut stats = vec![CcsoAccumulator::new(); planes * ladder.len() * grid.cols];
        let mut bands = vec![
            CcsoAccumulator::<BO_BANDS>::new();
            if collect_bands { planes * grid.cols } else { 0 }
        ];
        let tiles = self.tile_starts(core);
        let x_clamps: Vec<(isize, isize)> = (0..grid.cols)
            .map(|col| luma_clamp(tiles.1, col << grid.luma_size_log2, luma_width))
            .collect();
        let mut unique_taps: Vec<[(isize, isize); 2]> = Vec::new();
        let tap_indices: Vec<usize> = taps
            .iter()
            .map(|pair| {
                unique_taps
                    .iter()
                    .position(|existing| existing == pair)
                    .unwrap_or_else(|| {
                        let idx = unique_taps.len();
                        unique_taps.push(*pair);
                        idx
                    })
            })
            .collect();
        let mut center_buf = Vec::new();
        let mut tap_bufs: Vec<[Vec<T>; 2]> = vec![[Vec::new(), Vec::new()]; unique_taps.len()];
        let mut active_spans: Vec<(usize, Range<usize>)> = Vec::with_capacity(grid.cols);
        let luma_samples = luma.samples();
        let gather_row = |dst: &mut Vec<T>,
                          y_luma: isize,
                          (min_y, max_y): (isize, isize),
                          (dx, dy): (isize, isize),
                          (width, sub_x): (usize, usize),
                          unit_x: &dyn Fn(usize) -> usize| {
            let ly = (y_luma + dy).clamp(min_y, max_y) as usize;
            let Some(luma_row) = luma_samples.get(ly * luma_stride..ly * luma_stride + luma_width)
            else {
                dst.clear();
                dst.resize(width, T::default());
                return;
            };
            if sub_x != 0 {
                dst.resize(width, T::default());
                let unit = if tiles.1.is_none() { width } else { unit_x(1) };
                return chroma_tap(self.backend, luma_row, dst, &x_clamps, unit.max(1), dx);
            }
            dst.clear();
            if dx == 0 {
                dst.extend_from_slice(&luma_row[..width]);
                return;
            }
            for (col, &(min_x, max_x)) in x_clamps.iter().enumerate() {
                let x0 = unit_x(col);
                let x1 = unit_x(col + 1);
                if x0 >= x1 {
                    continue;
                }
                let first_in = (min_x - dx).max(x0 as isize) as usize;
                let last_ex = (max_x + 1 - dx).min(x1 as isize).max(first_in as isize) as usize;
                let left_fill = first_in.min(x1) - x0;
                if left_fill > 0 {
                    dst.resize(dst.len() + left_fill, luma_row[min_x as usize]);
                }
                if last_ex > first_in {
                    let src_start = (first_in as isize + dx) as usize;
                    let len = last_ex - first_in;
                    dst.extend_from_slice(&luma_row[src_start..src_start + len]);
                }
                let right_fill = x1 - last_ex.min(x1);
                if right_fill > 0 {
                    dst.resize(dst.len() + right_fill, luma_row[max_x as usize]);
                }
            }
        };
        let joint_chroma = planes == 3
            && self.source[1]
                .zip(self.source[2])
                .is_some_and(|(u, v)| u.visible_size() == v.visible_size());
        let groups: [&[(usize, PlaneId)]; 3] = if joint_chroma {
            [&[(0, PlaneId::Y)], &[(1, PlaneId::U), (2, PlaneId::V)], &[]]
        } else {
            [
                if planes > 0 { &[(0, PlaneId::Y)] } else { &[] },
                if planes > 1 { &[(1, PlaneId::U)] } else { &[] },
                if planes > 2 { &[(2, PlaneId::V)] } else { &[] },
            ]
        };
        for group in groups {
            let Some(&(first_plane, _)) = group.first() else {
                continue;
            };
            let (sub_x, sub_y) = if first_plane == 0 {
                (0, 0)
            } else {
                (
                    usize::from(format.subsampling_x()),
                    usize::from(format.subsampling_y()),
                )
            };
            let mut plane_refs = [(None, None); 2];
            for (slot, &(plane, id)) in plane_refs.iter_mut().zip(group) {
                *slot = (
                    Some(self.source[plane].ok_or_else(missing)?),
                    Some(filtered.plane(id).ok_or_else(missing)?),
                );
            }
            let size = plane_refs[0].0.ok_or_else(missing)?.visible_size();
            let unit_x = |col: usize| ((col << grid.luma_size_log2) >> sub_x).min(size.width());
            let step_w = bru_sb.map_or(usize::MAX, |sb| (unit_luma.min(sb) >> sub_x).max(1));
            let top = (row << grid.luma_size_log2) >> sub_y;
            let bottom = (((row + 1) << grid.luma_size_log2) >> sub_y).min(size.height());
            let (min_y, max_y) = luma_clamp(tiles.0, row << grid.luma_size_log2, luma_height);
            for y in top..bottom {
                let y_luma = y << sub_y;
                active_spans.clear();
                for col in 0..grid.cols {
                    let (x0, x1) = (unit_x(col), unit_x(col + 1));
                    if x0 >= x1 {
                        continue;
                    }
                    match bru_modes.as_ref() {
                        None => active_spans.push((col, x0..x1)),
                        Some(&(sb, sb_cols, ref active)) => {
                            let sb_row = y_luma / sb;
                            let mut x = x0;
                            while x < x1 {
                                let end = x.saturating_add(step_w).min(x1);
                                let sb_col = (x << sub_x) / sb;
                                let is_active = active
                                    .get(sb_row * sb_cols + sb_col)
                                    .copied()
                                    .unwrap_or(true);
                                if is_active {
                                    if let Some((last_col, last_span)) = active_spans.last_mut()
                                        && *last_col == col
                                        && last_span.end == x
                                    {
                                        last_span.end = end;
                                    } else {
                                        active_spans.push((col, x..end));
                                    }
                                }
                                x = end;
                            }
                        }
                    }
                }
                if active_spans.is_empty() {
                    continue;
                }
                let y_luma = y_luma as isize;
                gather_row(
                    &mut center_buf,
                    y_luma,
                    (min_y, max_y),
                    (0, 0),
                    (size.width(), sub_x),
                    &unit_x,
                );
                for (pair, bufs) in unique_taps.iter().zip(&mut tap_bufs) {
                    gather_row(
                        &mut bufs[0],
                        y_luma,
                        (min_y, max_y),
                        pair[0],
                        (size.width(), sub_x),
                        &unit_x,
                    );
                    gather_row(
                        &mut bufs[1],
                        y_luma,
                        (min_y, max_y),
                        pair[1],
                        (size.width(), sub_x),
                        &unit_x,
                    );
                }
                for (&(plane, _), &(source, filtered_plane)) in group.iter().zip(&plane_refs) {
                    let (Some(source), Some(filtered_plane)) = (source, filtered_plane) else {
                        return Err(missing());
                    };
                    let stride = filtered_plane.stride_samples();
                    let (Some(source_row), Some(filtered_row)) = (
                        source.readable_row(y),
                        filtered_plane
                            .samples()
                            .get(y * stride..y * stride + size.width()),
                    ) else {
                        return Err(missing());
                    };
                    if collect_bands {
                        let base = plane * grid.cols;
                        for (col, span) in &active_spans {
                            bands[base + col].add_bands(
                                self.backend,
                                (
                                    &center_buf[span.clone()],
                                    &source_row[span.clone()],
                                    &filtered_row[span.clone()],
                                ),
                                band_shift - 3,
                            );
                        }
                    }
                    for (candidate, (&(_, scale, quant), &tap_idx)) in
                        ladder.iter().zip(&tap_indices).enumerate()
                    {
                        let [tap0_buf, tap1_buf] = &tap_bufs[tap_idx];
                        let quant_step = ccso_quant_step(scale, quant);
                        let base = (plane * ladder.len() + candidate) * grid.cols;
                        for (col, span) in &active_spans {
                            let samples = CcsoRow {
                                center: &center_buf[span.clone()],
                                tap0: &tap0_buf[span.clone()],
                                tap1: &tap1_buf[span.clone()],
                                source: &source_row[span.clone()],
                                filtered: &filtered_row[span.clone()],
                            };
                            stats[base + col].add(self.backend, samples, quant_step, band_shift);
                        }
                    }
                }
            }
        }
        Ok((
            stats.iter().map(CcsoAccumulator::stats).collect(),
            bands.iter().map(CcsoAccumulator::stats).collect(),
        ))
    }

    /// The `MiRowStarts` and `MiColStarts` of the frame when its filters stay
    /// inside their tile, `None` when they read the whole picture.
    pub(super) fn tile_starts<'c>(
        &self,
        core: &'c FrameHeaderCore,
    ) -> (Option<&'c [u32]>, Option<&'c [u32]>) {
        let across = self.seq.filter.disable_loopfilters_across_tiles;
        match core.tile_info.as_ref().filter(|_| across) {
            Some(info) => (Some(&info.mi_row_starts[..]), Some(&info.mi_col_starts[..])),
            None => (None, None),
        }
    }
}

/// The § 7.19.1 luma clamp range of the unit that starts at luma sample
/// `start` on a picture axis of `len` samples: its tile with `starts`, else
/// the picture.
pub(super) fn luma_clamp(starts: Option<&[u32]>, start: usize, len: usize) -> (isize, isize) {
    let frame_max = len as isize - 1;
    let Some(starts) = starts else {
        return (0, frame_max);
    };
    let mi = start / 4;
    starts
        .windows(2)
        .find(|pair| (pair[0] as usize..pair[1] as usize).contains(&mi))
        .map_or((0, frame_max), |pair| {
            let min = (pair[0] as isize * 4).min(frame_max);
            (min, (pair[1] as isize * 4 - 1).min(frame_max).max(min))
        })
}
