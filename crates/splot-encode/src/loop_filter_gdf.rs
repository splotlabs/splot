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

#[cfg(test)]
use crate::encoder_syntax::apply_loop_filters;
use crate::encoder_syntax::{
    GdfBlockMap, GdfFlags, GdfGrid, LrUnit, LrUnitType, RestorationSources, apply_loop_restoration,
    gdf_errors_with_recorder, tile_count,
};
use crate::headers::{FrameFilterParams, FrameGdf};
use crate::symbol_encoder::adapt_cdf_u16;
use splot_core::headers::frame::FrameHeaderCore;
use splot_core::symbol::Symbol;
use splot_recon::{DecodedFrame, PlaneId};

use super::ccso::rd;
use super::samples::Stage;
#[cfg(test)]
use super::samples::plane_sse;
use super::{FilterSyntax, Search, coding};
use crate::error::{Error, Result};
use crate::intra_frame::map_tiles;
use crate::kernels::gdf;
use crate::padded_source::PaddedSource;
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
    /// Reads the kept deblocked frame, and the kept CDEF and CCSO output or a
    /// new one.
    #[inline(never)]
    pub(super) fn gdf(
        &self,
        params: &FrameFilterParams,
        syntax: &FilterSyntax,
        count: usize,
    ) -> Result<Option<(FrameGdf, Vec<u8>)>> {
        let deblocked = self.frames.frame(Stage::Deblocked);
        let cdef_ccso = self
            .frames
            .has(Stage::Filtered)
            .then(|| self.frames.frame(Stage::Filtered));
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
        let cdef_owned = if let Some(cached) = cdef_ccso {
            let _ = cached;
            None
        } else if params.cdef_strengths.is_empty() && params.ccso.iter().all(|p| !p.ccso_planes) {
            None
        } else {
            let unrestored = FrameFilterParams {
                lr_luma_unit_size: None,
                lr_luma_wiener_ns: None,
                lr_chroma_unit_size: None,
                lr_chroma_wiener_ns: [None; 2],
                ..*params
            };
            let core = self.header(&unrestored)?;
            Some(
                crate::encoder_syntax::apply_loop_filters(
                    self.seq,
                    &core,
                    self.recorder,
                    self.frames.frame(Stage::Recon),
                    (&syntax.cdef_indices, &syntax.ccso_blocks, None),
                    &[],
                )
                .map_err(coding("loop filters"))?,
            )
        };
        let cdef = cdef_ccso.or(cdef_owned.as_ref()).unwrap_or(deblocked);
        let off_owned = if lr_on.is_empty() {
            None
        } else {
            let lr_core = self.header(&FrameFilterParams {
                gdf: None,
                ..*params
            })?;
            Some(
                apply_loop_restoration(
                    self.seq,
                    &lr_core,
                    self.recorder,
                    RestorationSources {
                        deblocked,
                        filtered: cdef,
                    },
                    &lr_on,
                )
                .map_err(coding("loop restoration"))?,
            )
        };
        let off = off_owned.as_ref().unwrap_or(cdef);
        let grid = GdfGrid::new(self.seq, &first).map_err(coding("gdf grid"))?;
        let all_on = grid.map_or_else(Vec::new, |grid| vec![1u8; grid.rows * grid.cols]);
        let (source, height) = (self.source, self.info.coded_luma_size().height());
        let (seq, refs) = (self.seq, self.refs);
        let flags = GdfFlags {
            blocks: &all_on,
            refs,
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
        let shift = 12 - bit_depth;
        let max = self.info.bit_depth().max_sample();
        let per_qc = map_tiles(self.pool, qc_cores, |(qc, core)| {
            let (width, errors) =
                gdf_errors_with_recorder(seq, &core, (deblocked, cdef), flags, Some(self.recorder))
                    .map_err(coding("gdf"))?;
            let sums = unit_scale_sums(
                source,
                (&core, grid, height),
                (off, &errors, width),
                (shift, max),
            )?;
            Ok((qc, sums))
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
                let deltas: Vec<i64> = sums
                    .iter()
                    .map(|sum| sum[scale] as i64 - sum[0] as i64)
                    .collect();
                #[cfg(test)]
                {
                    let core = self.header(&FrameFilterParams {
                        gdf: Some(gdf),
                        ..*params
                    })?;
                    let on = apply_loop_filters(
                        seq,
                        &core,
                        self.recorder,
                        self.frames.frame(Stage::Recon),
                        (&syntax.cdef_indices, &syntax.ccso_blocks, Some(flags)),
                        &lr_on,
                    )
                    .map_err(coding("loop filters"))?;
                    if unit_deltas(source, (&core, grid, height), (&on, off))? != deltas {
                        return Err(Error::Unsupported {
                            what: "GDF errors that differ from the filter chain",
                        });
                    }
                }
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

/// The luma squared error per unit of `grid` in raster order (one unit
/// without a grid) of `off` and of `off` with GDF `errors` (rows `width`
/// wide) at `GdfPixScale` 1 to 4, as [`gdf::scale_sse_simd`] sums them;
/// luma rows follow the unit that governs their stripe in a frame `height`
/// coded rows high.
fn unit_scale_sums(
    source: &PaddedSource,
    (core, grid, height): (&FrameHeaderCore, Option<GdfGrid>, usize),
    (off, errors, width): (&DecodedFrame<u16>, &[i16], usize),
    (shift, max): (u32, u16),
) -> Result<Vec<[u64; 5]>> {
    let (Some(source), Some(lr)) = (source.views()[0], off.plane(PlaneId::Y)) else {
        return Err(Error::Unsupported {
            what: "a GDF frame without luma",
        });
    };
    let (stride, size) = (lr.stride_samples(), source.visible_size());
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
                lr.samples().get(y * stride + left..y * stride + right),
                errors.get(y * width + left..y * width + right),
                source.row(y).get(left..right),
            );
            let (Some(lr), Some(err), Some(src)) = rows else {
                return Err(Error::Unsupported {
                    what: "a GDF row outside the frame",
                });
            };
            gdf::scale_sse_simd((lr, err, src), (shift, max), &mut sums[row * cols + col]);
        }
    }
    Ok(sums)
}

/// The luma squared-error change of GDF per unit of `grid` in raster order
/// (one unit without a grid), `on` against `off`; luma rows follow the unit
/// that governs their stripe in a frame `height` coded rows high.
#[cfg(test)]
fn unit_deltas(
    source: &PaddedSource,
    (core, grid, height): (&FrameHeaderCore, Option<GdfGrid>, usize),
    (on, off): (&DecodedFrame<u16>, &DecodedFrame<u16>),
) -> Result<Vec<i64>> {
    let source = source.views()[0].unwrap();
    let [on, off] = [on, off].map(|frame| frame.plane(PlaneId::Y).unwrap());
    let delta = |rect| plane_sse(source, on, rect) as i64 - plane_sse(source, off, rect) as i64;
    let Some(grid) = grid else {
        return Ok(vec![delta((0, 0, usize::MAX, usize::MAX))]);
    };
    let mut deltas = vec![0i64; grid.rows * grid.cols];
    for y in 0..source.height() {
        let row = grid.unit_row(core, y, height).map_err(coding("gdf grid"))?;
        for col in 0..grid.cols {
            deltas[row * grid.cols + col] += delta((col * grid.block_size, y, grid.block_size, 1));
        }
    }
    Ok(deltas)
}
