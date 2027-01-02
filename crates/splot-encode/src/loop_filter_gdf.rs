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

use crate::encoder_syntax::{GdfBlockMap, GdfFlags, GdfGrid, tile_count};
use crate::headers::{FrameFilterParams, FrameGdf};
use crate::symbol_encoder::adapt_cdf_u16;
use splot_core::headers::frame::FrameHeaderCore;
use splot_core::symbol::Symbol;

use super::ccso::rd;
#[cfg(test)]
use super::samples::PLANES;
use super::samples::Stage;
use super::weights::scale_i64_q8;
use super::{Search, coding};
use crate::error::{Error, Result};
use crate::rd::{Bits, Lambda, symbol_cost};

/// The 8-bit-equivalent `base_q_idx` from which frames try
/// `gdf_pic_scale_idx` 2 and 3 first; below the first, 1.
const SCALE_QINDEX: [u32; 2] = [125, 155];

fn scale_from_qindex(qindex: u32, bit_depth: u32) -> u8 {
    let q8 = qindex.saturating_sub(24 * bit_depth.saturating_sub(8));
    1 + SCALE_QINDEX.iter().filter(|&&q| q8 >= q).count() as u8
}

/// Every `(gdf_pic_qc_idx, gdf_pic_scale_idx)` in the order a frame of
/// `qindex` at `bit_depth` tries them: the largest `gdf_pic_qc_idx` with the
/// scale index of [`SCALE_QINDEX`] first, then by distance from it.
#[cfg(test)]
pub(super) fn candidates(qindex: u32, bit_depth: u32) -> [(u8, u8); 16] {
    let scale = scale_from_qindex(qindex, bit_depth);
    let mut pairs: [(u8, u8); 16] = core::array::from_fn(|i| (i as u8 / 4, i as u8 % 4));
    crate::sort_small_by_key(&mut pairs, |&(qc, s)| (3 - qc + s.abs_diff(scale), 3 - qc));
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

struct BestGdf {
    cost: i128,
    gdf: FrameGdf,
    flags: Vec<u8>,
    errors: (usize, Vec<i16>),
    #[cfg(test)]
    sums: Vec<[u64; 4]>,
}

fn all_off_symbol_cost(
    tile_units: &[Vec<usize>],
    start: &[u16],
    row: &mut [u16],
    lambda: Lambda,
) -> Result<i128> {
    let mut cost = 0;
    for indices in tile_units {
        row.copy_from_slice(start);
        for &_index in indices {
            cost += rd(0, symbol_cost(row, 0), lambda);
            adapt_cdf_u16(row, Symbol::new(0)).map_err(coding("use_gdf CDF"))?;
        }
    }
    Ok(cost)
}

impl Search<'_> {
    /// The GDF choice on top of `params`, parameterized by `self.fast_level`
    /// and `count`; `None` keeps GDF off. The last kept frame becomes the
    /// output of the choice.
    #[inline(never)]
    pub(super) fn gdf(
        &mut self,
        params: &FrameFilterParams,
        count: usize,
    ) -> Result<Option<(FrameGdf, Vec<u8>)>> {
        if count == 0 {
            return Ok(None);
        }
        let bit_depth = u32::from(self.info.bit_depth().bits());
        let qindex_scale = scale_from_qindex(self.qindex, bit_depth);
        let mut scale_order: [u8; 4] = core::array::from_fn(|s| s as u8);
        crate::sort_small_by_key(&mut scale_order, |&s| (s.abs_diff(qindex_scale), s));

        let frame_is_intra = self.first_pass.frame_is_intra == Some(true);
        let qp_diff = self.qindex as i32
            - if frame_is_intra { 85 } else { 110 }
            - 24 * (bit_depth as i32 - 8);
        let base_qp_idx = ((qp_diff - 37) / 25).clamp(0, 2) as u8;
        let lr_active = self.frames.has(Stage::Restored);
        let target_qp = if lr_active { 2u8 } else { 3u8 };
        let qc_start = target_qp.saturating_sub(base_qp_idx).min(3);

        let first = self.header(&FrameFilterParams {
            gdf: Some(FrameGdf {
                qc_idx: qc_start,
                scale_idx: scale_order[0],
            }),
            ..*params
        })?;
        if has_lossless_segment(&first) {
            return Ok(None);
        }
        let grid = GdfGrid::new(self.seq, &first).map_err(coding("gdf grid"))?;
        let all_on = grid.map_or_else(Vec::new, |grid| vec![1u8; grid.rows * grid.cols]);
        let flags = GdfFlags {
            blocks: &all_on,
            refs: self.refs,
        };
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
        let header_bits = HEADER_BITS + u32::from(grid.is_some());
        let forced_single = self.seq.general.single_picture_header_flag && grid.is_some();
        let cost_all_off = match (forced_single, start.as_deref()) {
            (true, Some(start)) => {
                rd(0, Bits::whole(header_bits), self.lambda)
                    + all_off_symbol_cost(&tile_units, start, &mut row, self.lambda)?
            }
            _ => 0,
        };

        let single_pass = self.fast_level >= 2 || count <= 2;
        let off_sse = if single_pass {
            Vec::new()
        } else {
            self.frames.gdf_off_sse(&first, grid)?
        };
        let unit_weights = self
            .frames
            .has_weights()
            .then(|| {
                grid.map(|g| {
                    let side = g.block_size;
                    (0..g.rows * g.cols)
                        .map(|u| {
                            let (r, c) = (u / g.cols, u % g.cols);
                            self.frames.rect_weight_q8((c * side, r * side, side, side))
                        })
                        .collect::<Vec<u32>>()
                })
            })
            .flatten();

        let mut best: Option<BestGdf> = None;
        let mut deltas = Vec::new();
        let mut eval_qc = |frames: &super::samples::FilterFrames<'_>,
                           off_sse: &mut Vec<u64>,
                           qc_idx: u8|
         -> Result<i128> {
            let core = if qc_idx == qc_start {
                first.clone()
            } else {
                (self.header)(&FrameFilterParams {
                    gdf: Some(FrameGdf {
                        qc_idx,
                        scale_idx: scale_order[0],
                    }),
                    ..*params
                })?
            };
            let (sums, errors) = if single_pass {
                let (combined, errors) = frames.gdf_sums(&core, grid, flags)?;
                if off_sse.is_empty() {
                    *off_sse = combined.iter().map(|s| s[0]).collect();
                }
                let sums = combined
                    .into_iter()
                    .map(|s| [s[1], s[2], s[3], s[4]])
                    .collect();
                (sums, errors)
            } else {
                frames.gdf_sums_with_off(&core, grid, flags, off_sse, true)?
            };
            let mut qc_best: Option<(i128, u8, Vec<u8>)> = None;
            for &scale_idx in &scale_order {
                #[cfg(test)]
                super::record_trial(self.trial_counts.as_ref(), |c| &c.gdf_candidates);
                deltas.clear();
                deltas.extend(sums.iter().zip(off_sse.iter()).enumerate().map(
                    |(unit, (sum, &off))| {
                        let raw = sum[usize::from(scale_idx)] as i64 - off as i64;
                        unit_weights
                            .as_deref()
                            .map_or(raw, |ws| scale_i64_q8(raw, ws[unit]))
                    },
                ));
                let (trial_flags, unit_cost) = match (grid, start.as_deref()) {
                    (Some(_), Some(start)) => {
                        gdf_flags(&tile_units, &deltas, start, &mut row, self.lambda)?
                    }
                    _ => (
                        Vec::new(),
                        rd(deltas.iter().sum(), Bits::default(), self.lambda),
                    ),
                };
                let cost = unit_cost + rd(0, Bits::whole(header_bits), self.lambda);
                if qc_best.as_ref().is_none_or(|b| cost < b.0) {
                    qc_best = Some((cost, scale_idx, trial_flags));
                }
            }
            let qc_best_cost = qc_best.as_ref().map_or(i128::MAX, |b| b.0);
            let threshold = best.as_ref().map_or(cost_all_off, |b| b.cost);
            if let Some((cost, scale_idx, trial_flags)) = qc_best
                && cost < threshold
            {
                best = Some(BestGdf {
                    cost,
                    gdf: FrameGdf { qc_idx, scale_idx },
                    flags: trial_flags,
                    errors,
                    #[cfg(test)]
                    sums,
                });
            }
            Ok(qc_best_cost)
        };

        let mut mutable_off = off_sse;
        if single_pass {
            eval_qc(&self.frames, &mut mutable_off, qc_start)?;
        } else if self.fast_level == 1 {
            let qc_budget = (count / 4).clamp(1, 3);
            let cost_start = eval_qc(&self.frames, &mut mutable_off, qc_start)?;
            if qc_budget >= 2 {
                let qc_adj = if qc_start == 3 {
                    2
                } else if qc_start == 0 {
                    1
                } else if lr_active {
                    qc_start + 1
                } else {
                    qc_start - 1
                };
                let cost_adj = eval_qc(&self.frames, &mut mutable_off, qc_adj)?;
                if qc_budget >= 3 {
                    let step = qc_adj as i8 - qc_start as i8;
                    let next = if cost_adj < cost_start {
                        qc_adj as i8 + step
                    } else {
                        qc_start as i8 - step
                    };
                    if (0..=3).contains(&next) {
                        eval_qc(&self.frames, &mut mutable_off, next as u8)?;
                    }
                }
            }
        } else {
            let qc_budget = (count / 4).clamp(1, 4);
            let mut qc_order: [u8; 4] = [0, 1, 2, 3];
            crate::sort_small_by_key(&mut qc_order, |&qc| (qc.abs_diff(qc_start), 3 - qc));
            for &qc_idx in &qc_order[..qc_budget] {
                eval_qc(&self.frames, &mut mutable_off, qc_idx)?;
            }
        }

        let Some(winner) = best else {
            return Ok(None);
        };
        if !winner.flags.is_empty() && winner.flags.iter().all(|&f| f == 0) {
            return Ok(None);
        }
        self.frames.add_gdf(
            &first,
            (grid, &winner.flags),
            &winner.errors,
            winner.gdf.scale_idx,
        )?;
        #[cfg(test)]
        {
            let sse = winner
                .sums
                .iter()
                .zip(&mutable_off)
                .enumerate()
                .map(|(unit, (sum, &off))| match winner.flags.get(unit) {
                    Some(0) => off,
                    _ => sum[usize::from(winner.gdf.scale_idx)],
                })
                .sum::<u64>();
            assert_eq!(self.frames.sse(Stage::Restored, &PLANES[..1]), [sse]);
        }
        Ok(Some((winner.gdf, winner.flags)))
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
