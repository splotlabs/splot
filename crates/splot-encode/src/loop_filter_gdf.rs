// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The GDF choice of a frame: `gdf_pic_qc_idx`, `gdf_pic_scale_idx`
//! (§ 5.18.7.9) and the `use_gdf` flags (§ 5.20.10.3).
//!
//! GDF runs last in the filter chain and changes luma only, from inputs the
//! flags do not change (§ 7.20.5). The GDF `err` of a sample does not
//! depend on `GdfPixScale`, so the chain runs once up to GDF, `err` comes
//! from one GDF pass per `gdf_pic_qc_idx`, and one kernel pass gives the
//! exact squared error of each unit at all four scales. The flags then
//! follow by RD.

use crate::encoder_syntax::{GdfBlockMap, GdfFlags, GdfGrid, LrUnit, LrUnitType, tile_count};
use crate::headers::{FrameFilterParams, FrameGdf};
use crate::symbol_encoder::adapt_cdf_u16;
use splot_core::headers::frame::FrameHeaderCore;
use splot_core::symbol::Symbol;
#[cfg(test)]
use splot_recon::DecodedFrameInfo;

use super::ccso::rd;
#[cfg(test)]
use super::samples::Region;
use super::samples::Stage;
use super::{FilterSyntax, Search, coding};
use crate::error::{Error, Result};
use crate::intra_frame::map_tiles;
use crate::rd::{Bits, Lambda, symbol_cost};

/// The 8-bit-equivalent `base_q_idx` from which frames try
/// `gdf_pic_scale_idx` 2 and 3 first; below the first, 1.
const SCALE_QINDEX: [u32; 2] = [125, 155];

/// Every `(gdf_pic_qc_idx, gdf_pic_scale_idx)` in the order a frame of
/// `qindex` at `bit_depth` tries them: the largest `gdf_pic_qc_idx` with the
/// scale index of [`SCALE_QINDEX`] first, then by distance from it.
pub(super) fn candidates(qindex: u32, bit_depth: u32) -> [(u8, u8); 16] {
    let q8 = qindex.saturating_sub(24 * bit_depth.saturating_sub(8));
    let scale = 1 + SCALE_QINDEX.iter().filter(|&&q| q8 >= q).count() as u8;
    let mut pairs: [(u8, u8); 16] = core::array::from_fn(|i| (i as u8 / 4, i as u8 % 4));
    pairs.sort_by_key(|&(qc, s)| (3 - qc + s.abs_diff(scale), 3 - qc));
    pairs
}

/// Whether the frame `core` has a lossless segment, whose samples GDF leaves
/// alone; the search then keeps GDF off.
pub(super) fn has_lossless_segment(core: &FrameHeaderCore) -> bool {
    core.lossless_info
        .is_some_and(|info| info.has_lossless_segment)
}

/// `gdf_pic_qc_idx` and `gdf_pic_scale_idx` bits; `gdf_per_block` adds one
/// where a grid codes it.
const HEADER_BITS: u32 = 4;

impl Search<'_> {
    /// The GDF choice on top of `params` and `syntax`, from the first
    /// `candidates` entries of [`candidates`]; `None` keeps GDF off.
    /// Keeps the frames of the earlier stages that it reads and the search has
    /// not kept, and drops them at the end.
    #[inline(never)]
    pub(super) fn gdf(
        &mut self,
        params: &FrameFilterParams,
        syntax: &FilterSyntax,
        count: usize,
    ) -> Result<Option<(FrameGdf, Vec<u8>)>> {
        let bit_depth = u32::from(self.info.bit_depth().bits());
        let order = candidates(self.qindex, bit_depth);
        let chosen = &order[..count.min(order.len())];
        let Some(&(first_qc, first_scale)) = chosen.first() else {
            return Ok(None);
        };
        let first = self.header(&FrameFilterParams {
            gdf: Some(FrameGdf {
                qc_idx: first_qc,
                scale_idx: first_scale,
            }),
            ..*params
        })?;
        if has_lossless_segment(&first) {
            return Ok(None);
        }
        let lr_on: Vec<(LrUnit, LrUnitType)> = syntax.lr_on.iter().map(|(&u, &t)| (u, t)).collect();
        let active = !params.cdef_strengths.is_empty() || params.ccso.iter().any(|p| p.ccso_planes);
        let temporary = active && !self.frames.has(Stage::Filtered);
        if temporary {
            let unrestored = FrameFilterParams {
                lr_luma_unit_size: None,
                lr_luma_wiener_ns: None,
                lr_chroma_unit_size: None,
                lr_chroma_wiener_ns: [None; 2],
                ..*params
            };
            self.filter(&unrestored, syntax)?;
        }
        if !lr_on.is_empty() {
            let core = self.header(&FrameFilterParams {
                gdf: None,
                ..*params
            })?;
            let steps = (Stage::Filtered, Stage::Restored);
            self.frames
                .advance(steps, &core, (&[], &[], None), &lr_on)?;
        }
        let grid = GdfGrid::new(self.seq, &first).map_err(coding("gdf grid"))?;
        let all_on = grid.map_or_else(Vec::new, |grid| vec![1u8; grid.rows * grid.cols]);
        let flags = GdfFlags {
            blocks: &all_on,
            refs: self.refs,
        };
        let mut qc_cores: Vec<(u8, FrameHeaderCore)> = Vec::new();
        for &(qc_idx, scale_idx) in chosen {
            if qc_cores.iter().all(|(qc, _)| *qc != qc_idx) {
                let core = if qc_idx == first_qc {
                    first.clone()
                } else {
                    self.header(&FrameFilterParams {
                        gdf: Some(FrameGdf { qc_idx, scale_idx }),
                        ..*params
                    })?
                };
                qc_cores.push((qc_idx, core));
            }
        }
        let per_qc = map_tiles(self.pool, qc_cores, |(qc, core)| {
            Ok((qc, self.frames.gdf_sums(&core, grid, flags)?))
        })?;
        let tried = chosen
            .iter()
            .map(|&(qc_idx, scale_idx)| {
                let gdf = FrameGdf { qc_idx, scale_idx };
                let sums = per_qc
                    .iter()
                    .find(|(qc, _)| *qc == qc_idx)
                    .map(|(_, sums)| sums)
                    .ok_or(Error::Unsupported {
                        what: "a GDF candidate without errors",
                    })?;
                let scale = usize::from(scale_idx) + 1;
                #[cfg(test)]
                {
                    let core = self.header(&FrameFilterParams {
                        gdf: Some(gdf),
                        ..*params
                    })?;
                    let (units, rows) = unit_rows(&core, grid, self.info)?;
                    let choices = (
                        &syntax.cdef_indices[..],
                        &syntax.ccso_blocks[..],
                        Some(flags),
                    );
                    let off = self.frames.sse(Stage::Restored, &rows);
                    let on = self
                        .frames
                        .trial(Stage::Recon, &core, choices, &lr_on, &rows)?;
                    let mut chain = vec![(0, 0); sums.len()];
                    for (unit, (off, on)) in units.into_iter().zip(off.into_iter().zip(on.0)) {
                        chain[unit] = (chain[unit].0 + off, chain[unit].1 + on);
                    }
                    let sums = sums.iter().map(|sum| (sum[0], sum[scale]));
                    if !chain.into_iter().eq(sums) {
                        return Err(Error::Unsupported {
                            what: "GDF errors that differ from the filter chain",
                        });
                    }
                }
                let deltas: Vec<i64> = sums
                    .iter()
                    .map(|sum| sum[scale] as i64 - sum[0] as i64)
                    .collect();
                Ok((gdf, deltas))
            })
            .collect::<Result<Vec<_>>>()?;
        let start = if grid.is_some() {
            Some(self.start.use_gdf_cdf().map_err(coding("use_gdf CDF"))?)
        } else {
            None
        };
        let tile_units = if let Some(grid) = grid {
            let mut tiles = Vec::with_capacity(tile_count(&first));
            for tile in 0..tile_count(&first) {
                let map = GdfBlockMap::new(self.seq, &first, tile).map_err(coding("gdf map"))?;
                let indices: Vec<usize> = map
                    .units()
                    .into_iter()
                    .map(|(row, col)| row * grid.cols + col)
                    .collect();
                tiles.push(indices);
            }
            tiles
        } else {
            Vec::new()
        };
        let mut row = start
            .as_ref()
            .map_or_else(Vec::new, |cdf| vec![0u16; cdf.len()]);
        let mut best: Option<(i128, FrameGdf, Vec<u8>)> = None;
        for (gdf, deltas) in tried {
            #[cfg(test)]
            super::record_trial(self.trial_counts.as_ref(), |c| &c.gdf_candidates);
            let (flags, cost) = match (grid, start.as_deref()) {
                (Some(_), Some(start)) => {
                    gdf_flags(&tile_units, &deltas, start, &mut row, self.lambda)?
                }
                _ => (
                    Vec::new(),
                    rd(deltas.iter().sum(), Bits::default(), self.lambda),
                ),
            };
            let header = HEADER_BITS + u32::from(grid.is_some());
            let cost = cost + rd(0, Bits::whole(header), self.lambda);
            if cost < best.as_ref().map_or(0, |best| best.0) {
                best = Some((cost, gdf, flags));
            }
        }
        self.frames.drop_after(if temporary {
            Stage::Deblocked
        } else {
            Stage::Filtered
        });
        Ok(best.map(|(_, gdf, flags)| (gdf, flags)))
    }
}

/// Turns each unit on when its squared-error change `deltas` pays for
/// the `use_gdf` rate of the CDF as it adapts in coding order. Returns
/// the flags in raster order and their RD cost.
fn gdf_flags(
    tile_units: &[Vec<usize>],
    deltas: &[i64],
    start: &[u16],
    row: &mut [u16],
    lambda: Lambda,
) -> Result<(Vec<u8>, i128)> {
    let mut flags = vec![0u8; deltas.len()];
    let mut cost = 0;
    for indices in tile_units {
        row.copy_from_slice(start);
        for &index in indices {
            let delta = *deltas.get(index).ok_or(Error::Unsupported {
                what: "a GDF unit outside the grid",
            })?;
            let (off, on) = (
                rd(0, symbol_cost(row, 0), lambda),
                rd(delta, symbol_cost(row, 1), lambda),
            );
            let take = on < off;
            adapt_cdf_u16(row, Symbol::new(u8::from(take))).map_err(coding("use_gdf CDF"))?;
            flags[index] = u8::from(take);
            cost += on.min(off);
        }
    }
    Ok((flags, cost))
}

/// The unit of `grid` (one unit without a grid) that governs each piece of a
/// luma row of the frame `core` with `info`, and the piece.
#[cfg(test)]
fn unit_rows(
    core: &FrameHeaderCore,
    grid: Option<GdfGrid>,
    info: DecodedFrameInfo,
) -> Result<(Vec<usize>, Vec<Region>)> {
    let Some(grid) = grid else {
        return Ok((vec![0], vec![super::samples::PLANES[0]]));
    };
    let (mut units, mut rows) = (Vec::new(), Vec::new());
    let height = info.coded_luma_size().height();
    for y in 0..height {
        let row = grid.unit_row(core, y, height).map_err(coding("gdf grid"))?;
        for col in 0..grid.cols {
            units.push(row * grid.cols + col);
            rows.push((0, (col * grid.block_size, y, grid.block_size, 1)));
        }
    }
    Ok((units, rows))
}
