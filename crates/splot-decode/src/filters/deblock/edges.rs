// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_recon::{
    BitDepth, DeblockEdge, ReconSample, deblock_filter_max_width, deblock_horizontal_edges_with,
    deblock_vertical_edge_band_with, deblock_vertical_edges_with,
};

use fearless_simd::{Simd, mask16x16, prelude::*, u8x32, u16x16};

use super::facts::{COVERED, EDGE_H, EDGE_V, LOSSLESS, PlaneFacts, SKIP, padded_stride};
use super::grid::{MiCell, MiGrid};
use super::{
    DeblockBlock, DeblockError, EdgeContext, GATHER_HALF, MAX_WIDTHS, MI_SIZE, PlaneCtx, PlanePass,
    SB_SIZE, StrengthCache, edge_decision, on_sub_pu_edge, starts_tile, sub_pu_base,
};

type ControlKey = (usize, usize, usize, (usize, usize), bool);
const SB_EDGE: u16 = 1 << 8;
const NO_FILTER: u16 = 1 << 9;
const GROUP: usize = 16;
const LANE_INDEX: [u16; GROUP] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
pub(super) const LONE_RUN: usize = 8;
const WINDOW: usize = LONE_RUN * MI_SIZE * 2 * GATHER_HALF;

const WIDTHS: [[u8; 32]; 2] = {
    let (mut tables, mut entry) = ([[0; 32]; 2], 0);
    while entry < 2 * 16 {
        let (chroma, byte): (usize, usize) = (entry / 16, entry % 16);
        let (neg, pos) =
            deblock_filter_max_width(4 << (byte % 8).saturating_sub(1), chroma == 1, true);
        let width = (if byte < 8 { pos } else { neg }) as u8;
        (tables[chroma][byte], tables[chroma][byte + 16]) = (width, width);
        entry += 1;
    }
    tables
};

gen_structs! {
    #[derive(Default)]
    pub(crate) struct PassEdges {
        edges: Vec<DeblockEdge>, rows: usize, cols: usize, stride: usize, first_row: usize,
        controls: [(Vec<u16>, ControlKey); 2], marks: Vec<u16>, live: Vec<bool>,
        seen: Vec<(MiCell, MiCell, DeblockEdge)>, repeat: Vec<bool>, strengths: [Option<Box<StrengthCache>>; 3],
    }
    pub(super) struct PassGeometry['a] {
        pub(super) mi_rows: usize, pub(super) mi_cols: usize, pub(super) tile_starts: Option<&'a [u32]>,
        pub(super) disable_loopfilters_across_tiles: bool, pub(super) width: usize, pub(super) height: usize,
    }
    #[derive(Clone, Copy)]
    struct Side[S: Simd] { keys: u16x16<S>, info: u16x16<S>, qindex: u16x16<S> }
    struct Strengths['a] { cache: &'a StrengthCache, last: (u16, [u16; 2]) }
    #[derive(Clone, Copy)]
    pub(super) struct LoneRun['a] { pub(super) x_p: usize, pub(super) y_p: usize, pub(super) edges: &'a [DeblockEdge] }
}

impl<'a> Strengths<'a> {
    def_fns! {
        fn new(cache: &'a StrengthCache) -> Self => Self { cache, last: (u16::MAX, [0; 2]) };
        #[inline]
        fn reuses_last[S: Simd](&self, simd: S, curr: u16x16<S>, prev: u16x16<S>) -> bool => {
            let last = u16x16::splat(simd, self.last.0);
            (curr.simd_eq(last) & prev.simd_eq(last)).all_true()
        };
        #[inline(always)]
        fn of[S: Simd](&mut self, simd: S, curr: u16x16<S>, prev: u16x16<S>) -> [u16x16<S>; 4] => {
            if self.reuses_last(simd, curr, prev) {
                let [q_thr, side] = self.last.1.map(|v| u16x16::splat(simd, v));
                return [q_thr, side, q_thr, side];
            }
            self.of_distinct(simd, [curr, prev])
        };
        #[cold] #[inline(never)]
        fn of_distinct[S: Simd](&mut self, simd: S, sides: [u16x16<S>; 2]) -> [u16x16<S>; 4] => {
            splot_core::in_scope!(simd, {
                let qindexes = sides.map(SimdBase::to_array);
                let (mut words, mut pending) = ([u16x16::splat(simd, 0); 4], u32::MAX);
                while let Some(&qindex) = qindexes.as_flattened().get(pending.trailing_zeros() as usize) {
                    let (q_thr, side) = self.cache.get(u32::from(qindex));
                    let strengths = [q_thr, side].map(|v| v.clamp(0, 0x7fff) as u16);
                    self.last = (qindex, strengths);
                    let [q_thr, side] = strengths.map(|v| u16x16::splat(simd, v));
                    for (index, lanes) in sides.into_iter().enumerate() {
                        let same = lanes.simd_eq(u16x16::splat(simd, qindex));
                        words[2 * index] = simd.select_u16x16(same, q_thr, words[2 * index]);
                        words[2 * index + 1] = simd.select_u16x16(same, side, words[2 * index + 1]);
                        pending &= !((same.to_bitmask() as u32) << (GROUP * index));
                    }
                }
                words
            })
        };
    }
}

def_fns! {
    #[inline(always)]
    fn decide_lanes[S: Simd, const PLANE: usize, const PASS: usize](
        simd: S, (curr, prev): (Side<S>, Side<S>), [curr_q, curr_side, prev_q, prev_side]: [u16x16<S>; 4],
        control: u16x16<S>, valid: mask16x16<S>,
    ) -> ([u16x16<S>; 4], bool) => {
        let splat = |v: u16| u16x16::splat(simd, v);
        let zero = splat(0);
        let set = |v: u16x16<S>, bit: u16| (v & bit).simd_eq(splat(bit));
        let uncovered = !(set(curr.info, COVERED) & set(prev.info, COVERED)) & valid;
        let block_edge = if PASS == 0 { EDGE_V } else { EDGE_H };
        let skipped = (curr.info & (block_edge | SKIP)).simd_eq(splat(SKIP));
        let strong = |q: u16x16<S>, side: u16x16<S>| !(q.simd_eq(zero) | side.simd_eq(zero));
        let apply = !(curr.keys.simd_eq(prev.keys) | skipped | set(control, NO_FILTER))
            & (strong(curr_q, curr_side) | strong(prev_q, prev_side)) & valid;
        let code = |info: u16x16<S>| (info >> (3 * PASS as u32)) & 7;
        let size = code(curr.info).min(code(prev.info)).min(control & 0xff);
        let table = u8x32::from_slice(simd, &WIDTHS[usize::from(PLANE != 0)]);
        let widths = simd.swizzle_dyn_within_blocks_u8x32(table, (size * 0x0101 + ((control & SB_EDGE) << 3)).bitcast::<u8x32<S>>());
        let combine = |c: u16x16<S>, p: u16x16<S>| { let sum = c + p; simd.select_u16x16(c.min(p).simd_eq(zero), sum, (sum + 1) >> 1) };
        let lossless = |info: u16x16<S>| (info & LOSSLESS) >> 7;
        let keep = |v: u16x16<S>| simd.select_u16x16(apply, v, zero);
        ([keep(combine(curr_q, prev_q)), keep(combine(curr_side, prev_side)), keep(widths.bitcast::<u16x16<S>>()), keep(lossless(prev.info) | lossless(curr.info) << 1)], uncovered.any_true())
    };
    const fn size_code(size: u32) -> u32 => match size.checked_ilog2() { Some(log) => log.saturating_sub(1), None => 0 };
    #[inline(always)]
    fn edge_at_blocks[const PLANE: usize, const PASS: usize](
        (curr, prev): (&DeblockBlock, &DeblockBlock), ctx: EdgeContext, geometry: &PassGeometry<'_>, strengths: &StrengthCache,
    ) -> Result<DeblockEdge, DeblockError> => {
        let EdgeContext { row, col, plane_sub_x, plane_sub_y, tile_edge, .. } = ctx;
        if geometry.disable_loopfilters_across_tiles && tile_edge { return Ok(DeblockEdge::NONE); }
        let sb_edge = PASS == 1 && (row * MI_SIZE).is_multiple_of(SB_SIZE) || PASS == 0 && tile_edge;
        let (x_p, y_p) = ((col * MI_SIZE) >> plane_sub_x, (row * MI_SIZE) >> plane_sub_y);
        let Some(decision) = edge_decision::<PASS>(curr, prev, x_p, y_p, ctx, strengths) else { return Ok(DeblockEdge::NONE); };
        let (mut filter_size, (dx, dy), reach) = (decision.filter_size, if PASS == 0 { (1, 0) } else { (0, 1) }, if PLANE == 0 { 16 } else { 8 });
        if x_p + dx * reach > geometry.width || y_p + dy * reach > geometry.height { filter_size = filter_size.min(reach); }
        let (neg, pos) = MAX_WIDTHS[usize::from(PLANE != 0)][usize::from(sb_edge)][filter_size.min(64)];
        if neg == 0 || pos == 0 { return Ok(DeblockEdge::NONE); }
        DeblockEdge::new(decision.q_thr, decision.side, neg.into(), pos.into(), decision.prev_lossless, decision.curr_lossless).ok_or(DeblockError::SampleFilter)
    };
    fn repeats[const PASS: usize]((curr, prev): (&DeblockBlock, &DeblockBlock), ctx: EdgeContext) -> bool => {
        let (sub_x, sub_y) = (ctx.plane_sub_x, ctx.plane_sub_y);
        let ((x_p, y_p), (dx, dy)) = (((ctx.col * MI_SIZE) >> sub_x, (ctx.row * MI_SIZE) >> sub_y), if PASS == 0 { (1, 0) } else { (0, 1) });
        let fixed = |(x, y): (usize, usize)| if PASS == 0 { x } else { y };
        curr.sub_pu_size.is_none() && prev.sub_pu_size.is_none()
            || (curr.prediction, curr.sub_pu_size) == (prev.prediction, prev.sub_pu_size)
            || fixed(sub_pu_base(curr, x_p, y_p, sub_x, sub_y)) != fixed(sub_pu_base(prev, x_p.saturating_sub(dx), y_p.saturating_sub(dy), sub_x, sub_y))
    };
    fn differs[T: ReconSample](new: &[T], old: impl IntoIterator<Item = T>) -> bool =>
        new.iter().zip(old).fold(0, |diff, (new, old)| diff | (new.to_u16() ^ old.to_u16())) != 0;
}

impl PassEdges {
    def_fns! {
        pub(super) fn has_storage(&self) -> bool =>
            self.edges.capacity() != 0 || self.controls.iter().any(|c| c.0.capacity() != 0)
                || self.marks.capacity() != 0 || self.seen.capacity() != 0 || self.live.capacity() != 0 || self.repeat.capacity() != 0;
        pub(super) fn for_frame(mut self) -> Self => {
            for (controls, _) in &mut self.controls { controls.clear(); }
            self
        };
        pub(super) fn clear_bru_inactive(&mut self, modes: &crate::filters::bru::BruModeMap, plane_pass: &super::PlanePass) => {
            let first = self.first_row << plane_pass.plane_sub_y;
            for row_index in 0..self.rows {
                let (r, row) = (first + row_index * plane_pass.row_step, row_index * self.stride);
                for col in 0..self.cols {
                    if !modes.active(r, col << plane_pass.plane_sub_x) && let Some(edge) = self.edges.get_mut(row + col) {
                        *edge = DeblockEdge::NONE;
                    }
                }
            }
        };
        pub(super) fn build(&mut self, backend: splot_core::simd::SimdBackend, grid: &MiGrid<'_>, plane_pass: &PlanePass, geometry: &PassGeometry<'_>) -> Result<(), DeblockError> =>
            match (plane_pass.plane, plane_pass.pass) {
                (0, 0) => self.build_specialized::<0, 0>(backend, grid, plane_pass, geometry),
                (0, _) => self.build_specialized::<0, 1>(backend, grid, plane_pass, geometry),
                (1, 0) => self.build_specialized::<1, 0>(backend, grid, plane_pass, geometry),
                (1, _) => self.build_specialized::<1, 1>(backend, grid, plane_pass, geometry),
                (2, 0) => self.build_specialized::<2, 0>(backend, grid, plane_pass, geometry),
                _ => self.build_specialized::<2, 1>(backend, grid, plane_pass, geometry),
            };
        fn build_specialized[const PLANE: usize, const PASS: usize](&mut self, backend: splot_core::simd::SimdBackend, grid: &MiGrid<'_>, plane_pass: &PlanePass, geometry: &PassGeometry<'_>) -> Result<(), DeblockError> => {
            let ((sub_x, sub_y), row_step) = ((plane_pass.plane_sub_x, plane_pass.plane_sub_y), plane_pass.row_step);
            let end = plane_pass.mi_row_range.1.min(geometry.mi_rows);
            let mut first = plane_pass.mi_row_range.0.div_ceil(row_step).saturating_mul(row_step);
            if PASS == 1 && first == 0 { first = row_step; }
            (self.first_row, self.rows, self.cols) = (first >> sub_y, end.saturating_sub(first).div_ceil(row_step), geometry.mi_cols.div_ceil(1 << sub_x));
            self.stride = padded_stride(self.cols);
            let len = self.rows * self.stride;
            if self.edges.len() < len {
                self.edges.try_reserve(len - self.edges.len()).map_err(|_| DeblockError::Allocation { plane: splot_recon::PlaneId::Y, context: "deblock edge decisions" })?;
                self.edges.resize(len, DeblockEdge::NONE);
            }
            self.live.clear();
            self.live.resize(if PASS == 0 { self.cols } else { self.rows }, false);
            let (qd, df, bd) = (plane_pass.quant_delta, plane_pass.df_delta_q, plane_pass.bit_depth);
            let mut strengths = self.strengths[PLANE].take().unwrap_or_else(|| Box::new(StrengthCache::new(qd, df, bd)));
            strengths.prepare(qd, df, bd);
            let result = self.build_specialized_with_strengths::<PLANE, PASS>(backend, grid, plane_pass, geometry, first, &strengths);
            self.strengths[PLANE] = Some(strengths);
            result
        };
        fn build_specialized_with_strengths[const PLANE: usize, const PASS: usize](&mut self, backend: splot_core::simd::SimdBackend, grid: &MiGrid<'_>, plane_pass: &PlanePass, geometry: &PassGeometry<'_>, first: usize, strengths: &StrengthCache) -> Result<(), DeblockError> => {
            let (sub_x, row_step) = (plane_pass.plane_sub_x, plane_pass.row_step);
            if !plane_pass.allow_df_sub_pu {
                let facts = grid.facts.ok_or(DeblockError::Workspace)?;
                return self.build_from_facts::<PLANE, PASS>(backend, facts, plane_pass, geometry, first, strengths);
            }
            if PASS == 0 {
                let (reach, mut inner): (usize, Option<(MiCell, DeblockEdge)>) = (if PLANE == 0 { 16 } else { 8 }, None);
                self.seen.clear(); self.seen.resize(self.cols, Default::default());
                self.repeat.clear(); self.repeat.resize(self.cols.div_ceil(GROUP), false);
                let same = |a: &[MiCell], b: &[MiCell]| a.len() == b.len() && a.iter().zip(b).fold(0, |d, (a, b)| d | (a.base ^ b.base)) == 0;
                for row_index in 0..self.rows {
                    let (r, row_out) = (first + row_index * row_step, row_index * self.stride);
                    self.edges[row_out] = DeblockEdge::NONE;
                    if self.cols <= 1 { continue; }
                    let ids = grid.row_cells::<PLANE>(r, self.cols)?;
                    let above = match row_index { 0 => None, _ => Some(grid.row_cells::<PLANE>(r - row_step, self.cols)?) };
                    for (group, start) in (1..self.cols).step_by(GROUP).enumerate() {
                        let end = (start + GROUP).min(self.cols);
                        let cells = start - 1..end;
                        if self.repeat[group] && above.is_some_and(|a| same(&a[cells.clone()], &ids[cells])) {
                            let above_out = row_out - self.stride;
                            self.edges.copy_within(above_out + start..above_out + end, row_out + start);
                            continue;
                        }
                        let (mut repeat, mut col_index) = (true, start);
                        while col_index < end {
                            let ((id, c), left) = ((ids[col_index], col_index << sub_x), ids[col_index - 1]);
                            if id != left {
                                let edge = match self.seen[col_index] {
                                    (sl, s, edge) if (sl, s) == (left, id) => edge,
                                    _ => {
                                        let blocks = (grid.record::<PLANE>(id, r, c)?, grid.record::<PLANE>(left, r, c)?);
                                        let ctx = plane_pass.edge_context(r, c, starts_tile(geometry.tile_starts, c));
                                        let edge = edge_at_blocks::<PLANE, 0>(blocks, ctx, geometry, strengths)?;
                                        if repeats::<0>(blocks, ctx) { self.seen[col_index] = (left, id, edge); } else { repeat = false; }
                                        edge
                                    }
                                };
                                self.edges[row_out + col_index] = edge;
                                self.live[col_index] |= !edge.is_none();
                                col_index += 1;
                                continue;
                            }
                            let prev = grid.record::<PLANE>(id, r, c)?;
                            let cells = col_index..col_index + ids[col_index..end].iter().take_while(|&&cell| cell == id).count();
                            col_index = cells.end;
                            self.edges[row_out + cells.start..row_out + cells.end].fill(DeblockEdge::NONE);
                            let Some(size) = prev.sub_pu_size else { continue; };
                            for k in cells {
                                if on_sub_pu_edge::<0>(prev, size, k * MI_SIZE, sub_x).is_none() { continue; }
                                let tile_edge = starts_tile(geometry.tile_starts, k << sub_x);
                                let alike = !tile_edge && k * MI_SIZE + reach <= geometry.width;
                                let edge = match inner {
                                    Some((cached, edge)) if alike && cached == id => edge,
                                    _ => edge_at_blocks::<PLANE, 0>((prev, prev), plane_pass.edge_context(r, k << sub_x, tile_edge), geometry, strengths)?,
                                };
                                if alike { inner = Some((id, edge)); }
                                self.edges[row_out + k] = edge;
                                self.live[k] |= !edge.is_none();
                            }
                        }
                        self.repeat[group] = repeat;
                    }
                }
                return Ok(());
            }
            let sub_y = plane_pass.plane_sub_y;
            for row_index in 0..self.rows {
                let r = first + row_index * row_step;
                let prev_r = r.checked_sub(1 << sub_y).ok_or(DeblockError::UncoveredMi { row: r, col: 0 })?;
                let (row_tile_edge, row_out) = (starts_tile(geometry.tile_starts, r), row_index * self.stride);
                let (curr_ids, prev_ids) = (grid.row_cells::<PLANE>(r, self.cols)?, grid.row_cells::<PLANE>(prev_r, self.cols)?);
                self.edges[row_out..row_out + self.cols].fill(DeblockEdge::NONE);
                let (mut row_live, mut col_index) = (false, 0);
                while col_index < self.cols {
                    let (c, ids) = (col_index << sub_x, (curr_ids[col_index], prev_ids[col_index]));
                    if ids.0 == ids.1 {
                        let run = 1 + curr_ids[col_index + 1..].iter().zip(&prev_ids[col_index + 1..]).take_while(|&(&a, &b)| a == ids.0 && b == ids.0).count();
                        let record = grid.record::<PLANE>(ids.0, r, c)?;
                        if record.sub_pu_size.is_some() {
                            let edge = edge_at_blocks::<PLANE, 1>((record, record), plane_pass.edge_context(r, c, row_tile_edge), geometry, strengths)?;
                            if !edge.is_none() { self.edges[row_out + col_index..row_out + col_index + run].fill(edge); row_live = true; }
                        }
                        col_index += run;
                        continue;
                    }
                    let (curr, prev) = (grid.record::<PLANE>(ids.0, r, c)?, grid.record::<PLANE>(ids.1, prev_r, c)?);
                    let ctx = plane_pass.edge_context(r, c, row_tile_edge);
                    let run = if repeats::<1>((curr, prev), ctx) {
                        curr_ids[col_index..].iter().zip(&prev_ids[col_index..]).take_while(|&(&a, &b)| (a, b) == ids).count()
                    } else { 1 };
                    let edge = edge_at_blocks::<PLANE, 1>((curr, prev), ctx, geometry, strengths)?;
                    if !edge.is_none() { self.edges[row_out + col_index..row_out + col_index + run].fill(edge); row_live = true; }
                    col_index += run;
                }
                self.live[row_index] = row_live;
            }
            Ok(())
        };
        fn build_from_facts[const PLANE: usize, const PASS: usize](&mut self, backend: splot_core::simd::SimdBackend, facts: &PlaneFacts, plane_pass: &PlanePass, geometry: &PassGeometry<'_>, first: usize, cache: &StrengthCache) -> Result<(), DeblockError> => {
            let (sub_x, mut strengths, (rows, cols, stride)) = (plane_pass.plane_sub_x, Strengths::new(cache), (self.rows, self.cols, self.stride));
            let (reach, disable) = (if PLANE == 0 { 16 } else { 8 }, geometry.disable_loopfilters_across_tiles);
            let control = |near: bool, sb_edge: bool, tile: bool| {
                size_code(if near { reach as u32 } else { 64 }) as u16 | if sb_edge || tile { SB_EDGE } else { 0 } | if tile && disable { NO_FILTER } else { 0 }
            };
            if PASS == 0 {
                let tiles = geometry.tile_starts.map_or((0, 0), |s| (s.as_ptr() as usize, s.len()));
                let key = (stride, geometry.width, sub_x, tiles, disable);
                let (controls, laid_out) = &mut self.controls[usize::from(PLANE != 0)];
                if *laid_out != key || controls.len() != stride {
                    controls.clear();
                    controls.extend((0..stride).map(|col| control(col * MI_SIZE + reach > geometry.width, false, starts_tile(geometry.tile_starts, col << sub_x))));
                    *laid_out = key;
                }
                self.marks.clear();
                self.marks.resize(stride, 0);
            }
            let offset = usize::from(PASS == 0);
            let span = cols.saturating_sub(offset).div_ceil(GROUP) * GROUP;
            splot_core::with_simd!(backend, simd => {
                let lane = u16x16::from_slice(simd, &LANE_INDEX);
                for row_index in 0..rows {
                    let (cell_row, r) = (self.first_row + row_index, first + row_index * plane_pass.row_step);
                    let uncovered = || DeblockError::UncoveredMi { row: r, col: 0 };
                    let curr = facts.row(cell_row, offset, span).ok_or_else(uncovered)?;
                    let prev = facts.row(cell_row - PASS, 0, span).ok_or_else(uncovered)?;
                    if PASS == 1 && curr[0].get(..cols).is_some_and(|k| prev[0].get(..cols) == Some(k)) && (0..span).step_by(GROUP).all(|at| {
                        let load = |w: &[u16]| u16x16::from_slice(simd, &w[at..at + GROUP]);
                        let valid = lane.simd_lt(u16x16::splat(simd, (cols - at).min(GROUP) as u16));
                        !((load(curr[1]) & load(prev[1]) & COVERED).simd_eq(u16x16::splat(simd, 0)) & valid).any_true()
                    }) { continue; }
                    let row_control = u16x16::splat(simd, if PASS == 1 {
                        control(cell_row * MI_SIZE + reach > geometry.height, (r * MI_SIZE).is_multiple_of(SB_SIZE), false)
                            | if starts_tile(geometry.tile_starts, r) && disable { NO_FILTER } else { 0 }
                    } else { 0 });
                    let out = row_index * stride;
                    self.edges[out] = DeblockEdge::NONE;
                    let mut row_marks = u16x16::splat(simd, 0);
                    let controls = if PASS == 0 { self.controls[usize::from(PLANE != 0)].0.get(offset..offset + span) } else { Some(&[][..]) };
                    let marks = if PASS == 0 { self.marks.get_mut(offset..offset + span) } else { Some(&mut [][..]) };
                    let mut same_left = false;
                    let above = if PASS == 0 && row_index > 0 && span != 0 {
                        let above = facts.row(cell_row - 1, 0, span + offset).ok_or_else(uncovered)?;
                        let first_cell = |[k, i, q]: [&[u16]; 3]| (k[0], i[0] & !EDGE_H, q[0]);
                        same_left = first_cell(above) == first_cell(prev);
                        Some(above.map(|w| w[offset..].as_chunks::<GROUP>().0))
                    } else { None };
                    let (done, rest) = self.edges.split_at_mut(out);
                    let above_edges = done.get(out.saturating_sub(stride) + offset..).unwrap_or_default();
                    let (Some(controls), Some(marks), Some(edges)) = (controls, marks, rest.get_mut(offset..offset + span)) else { return Err(DeblockError::Workspace); };
                    for (group, at) in (0..span).step_by(GROUP).enumerate() {
                        let lanes = at..at + GROUP;
                        let side = |[k, i, q]: [&[u16]; 3]| Side { keys: u16x16::from_slice(simd, &k[lanes.clone()]), info: u16x16::from_slice(simd, &i[lanes.clone()]), qindex: u16x16::from_slice(simd, &q[lanes.clone()]) };
                        let curr = side(curr);
                        if let Some(above) = above {
                            let [k, i, q] = above.map(|w| u16x16::from_slice(simd, &w[group]));
                            let same = ((curr.keys ^ k) | (curr.info ^ i) & !EDGE_H | (curr.qindex ^ q)).bitcast::<u8x32<_>>().simd_eq(0).to_bitmask();
                            let repeats = same_left && same == u64::from(u32::MAX);
                            same_left = same >> 30 == 3;
                            if let Some(above) = above_edges.get(lanes.clone()) && repeats {
                                edges[lanes].copy_from_slice(above);
                                continue;
                            }
                        }
                        let sides = (curr, side(prev));
                        let valid = lane.simd_lt(u16x16::splat(simd, (cols - offset - at).min(GROUP) as u16));
                        let control = if PASS == 0 { u16x16::from_slice(simd, &controls[lanes.clone()]) } else { row_control };
                        if sides.0.keys.simd_eq(sides.1.keys).all_true() {
                            let covered = |info: u16x16<_>| (info & COVERED).simd_eq(u16x16::splat(simd, COVERED));
                            if (!(covered(sides.0.info) & covered(sides.1.info)) & valid).any_true() { return Err(uncovered()); }
                            edges[lanes].fill(DeblockEdge::NONE);
                            continue;
                        }
                        let (words, uncovered_lane) = decide_lanes::<_, PLANE, PASS>(simd, sides, strengths.of(simd, sides.0.qindex, sides.1.qindex), control, valid);
                        if uncovered_lane { return Err(uncovered()); }
                        DeblockEdge::from_words(simd, words, edges.get_mut(lanes.clone()).and_then(|o| o.try_into().ok()).ok_or(DeblockError::Workspace)?);
                        if PASS == 0 { let m = &mut marks[lanes]; (u16x16::from_slice(simd, m) | words[0]).store_slice(m); } else { row_marks |= words[0]; }
                    }
                    if PASS == 1 { self.live[row_index] = !row_marks.simd_eq(u16x16::splat(simd, 0)).all_true(); }
                }
                Ok::<(), DeblockError>(())
            })?;
            if PASS == 0 { for (live, &mark) in self.live.iter_mut().zip(&self.marks) { *live = mark != 0; } }
            Ok(())
        };
        pub(super) fn tip[const PASS: usize](&mut self, (width, height): (usize, usize), unit: usize, mut edge: impl FnMut(usize) -> Result<DeblockEdge, DeblockError>) -> Result<(), DeblockError> => {
            if unit == 0 || !unit.is_multiple_of(MI_SIZE) { return Err(DeblockError::Workspace); }
            (self.first_row, self.rows, self.cols) = (0, height.div_ceil(MI_SIZE), width.div_ceil(MI_SIZE));
            self.stride = padded_stride(self.cols);
            let len = self.rows * self.stride;
            self.edges.clear();
            self.edges.try_reserve(len).map_err(|_| DeblockError::Allocation { plane: splot_recon::PlaneId::Y, context: "deblock TIP edges" })?;
            self.edges.resize(len, DeblockEdge::NONE);
            self.live.clear();
            self.live.resize(if PASS == 0 { self.cols } else { self.rows }, false);
            for line in (unit / MI_SIZE..self.live.len()).step_by(unit / MI_SIZE) {
                let edge = edge(line * MI_SIZE)?;
                self.live[line] = !edge.is_none();
                if PASS == 0 { for row in self.edges.chunks_exact_mut(self.stride) { row[line] = edge; } }
                else { self.edges[line * self.stride..line * self.stride + self.cols].fill(edge); }
            }
            Ok(())
        };
        pub(super) fn apply[T: ReconSample, const PASS: usize](&self, backend: splot_core::simd::SimdBackend, ctx: &mut PlaneCtx<'_, T>, bit_depth: BitDepth) -> Result<(), DeblockError> => {
            let (width, height, y_origin) = (ctx.width, ctx.height, ctx.y_origin);
            let lines = |count: usize, first: usize, limit: usize| count.min((limit / MI_SIZE).saturating_sub(first));
            let (outer, inner) = if PASS == 0 { (self.cols, self.rows) } else { (self.rows, self.cols) };
            let band = if PASS == 0 {
                let columns = (GATHER_HALF / MI_SIZE).min(outer)..(width.saturating_sub(GATHER_HALF) / MI_SIZE + 1).min(outer);
                let full = lines(inner, self.first_row, height);
                (if full == 0 { 0..0 } else { columns }, full)
            } else { (0..0, 0) };
            let mut next = 0;
            while next < outer {
                let line = next;
                next += 1;
                if PASS == 0 && line == band.0.start && !band.0.is_empty() {
                    let columns = band.0.clone();
                    let (samples, stride) = (&mut *ctx.samples, ctx.stride);
                    let first = (self.first_row * MI_SIZE - y_origin) * stride + columns.start * MI_SIZE;
                    let edges = self.edges.get(columns.start..).ok_or(DeblockError::Workspace)?;
                    let live = self.live.get(columns).ok_or(DeblockError::Workspace)?;
                    deblock_vertical_edge_band_with::<T>(backend, samples, stride, first, edges, (band.1, self.stride), live, bit_depth).map_err(|_| DeblockError::SampleFilter)?;
                    if band.1 >= inner { next = band.0.end; continue; }
                }
                if !self.live.get(line).copied().unwrap_or(true) { continue; }
                let edge_at = |k: usize| self.edges.get(if PASS == 0 { k * self.stride + line } else { line * self.stride + k }).copied().unwrap_or_default();
                let (x_p, y_p) = if PASS == 0 { (line * MI_SIZE, self.first_row * MI_SIZE) } else { (0, (self.first_row + line) * MI_SIZE) };
                let full = if PASS == 0 {
                    if band.0.contains(&line) { band.1 } else { 0 }
                } else {
                    let full = if y_p >= y_origin + GATHER_HALF && y_p + GATHER_HALF <= height { lines(inner, 0, width) } else { 0 };
                    if full > 0 {
                        let row = self.edges.get(line * self.stride..line * self.stride + full).ok_or(DeblockError::Workspace)?;
                        deblock_horizontal_edges_with::<T>(backend, &mut *ctx.samples, ctx.stride, (y_p - y_origin) * ctx.stride + x_p, row, bit_depth).map_err(|_| DeblockError::SampleFilter)?;
                    }
                    full
                };
                for start in (full..inner).step_by(LONE_RUN) {
                    let (mut run, count) = ([DeblockEdge::NONE; LONE_RUN], (inner - start).min(LONE_RUN));
                    for (k, edge) in run.iter_mut().take(count).enumerate() { *edge = edge_at(start + k); }
                    let run = &run[..count];
                    if run.iter().all(|edge| edge.is_none()) { continue; }
                    let (lx, ly) = if PASS == 0 { (x_p, y_p + start * MI_SIZE) } else { (start * MI_SIZE, y_p) };
                    LoneRun { x_p: lx, y_p: ly, edges: run }.filter::<T, PASS>(backend, ctx, bit_depth)?;
                }
            }
            Ok(())
        };
    }
}

impl LoneRun<'_> {
    def_fns! {
        pub(super) fn filter[T: ReconSample, const PASS: usize](self, backend: splot_core::simd::SimdBackend, ctx: &mut PlaneCtx<'_, T>, bit_depth: BitDepth) -> Result<(), DeblockError> => {
            let ((x, y, count), band_end) = ((self.x_p, self.y_p, self.edges.len()), (ctx.y_origin + ctx.band_rows).min(ctx.height));
            if count > LONE_RUN || PASS == 0 && y < ctx.y_origin { return Err(DeblockError::Workspace); }
            let (line, lines) = (2 * GATHER_HALF, count * MI_SIZE);
            let real = lines.min(if PASS == 0 { band_end.saturating_sub(y) } else { ctx.width.saturating_sub(x) });
            let ((low, high), base) = (if PASS == 0 { (0, ctx.width) } else { (ctx.y_origin, band_end) }, if PASS == 0 { x } else { y });
            let first = (low + GATHER_HALF).saturating_sub(base).min(line);
            let end = (high + GATHER_HALF).saturating_sub(base).clamp(first, line);
            if real == 0 || first == end { return Ok(()); }
            let mut storage = [T::default(); WINDOW];
            let window = &mut storage[..lines * line];
            if PASS == 0 {
                let start = base + first - GATHER_HALF;
                for (lane, samples) in window.chunks_exact_mut(line).enumerate() {
                    let row = ctx.row(y + lane.min(real - 1) - ctx.y_origin).and_then(|r| r.get(start..start + end - first)).ok_or(DeblockError::Workspace)?;
                    let (head, rest) = samples.split_at_mut(first);
                    let (middle, tail) = rest.split_at_mut(end - first);
                    middle.copy_from_slice(row); // splot-copy-ok: stage a lone run's window
                    head.fill(middle[0]);
                    tail.fill(middle[middle.len() - 1]);
                }
            } else {
                for (i, samples) in window.chunks_exact_mut(lines).enumerate() {
                    let row = ctx.row(base + i.clamp(first, end - 1) - GATHER_HALF - ctx.y_origin).ok_or(DeblockError::Workspace)?;
                    let (inside, past) = samples.split_at_mut(real);
                    inside.copy_from_slice(row.get(x..x + real).ok_or(DeblockError::Workspace)?); // splot-copy-ok: stage a lone run's window
                    past.fill(inside[real - 1]);
                }
            }
            let reach = self.edges.iter().fold(0, |r, e| r.max(e.max_width_pos()));
            (if PASS == 0 { deblock_vertical_edges_with(backend, window, line, GATHER_HALF, self.edges, bit_depth) }
             else { deblock_horizontal_edges_with(backend, window, lines, GATHER_HALF * lines, self.edges, bit_depth) })
                .map_err(|_| DeblockError::SampleFilter)?;
            let changed_outside = (first + reach > GATHER_HALF || GATHER_HALF + reach > end) && if PASS == 0 {
                let start = base + first - GATHER_HALF;
                (0..real).any(|lane| {
                    let new = &window[lane * line..(lane + 1) * line];
                    ctx.row(y + lane - ctx.y_origin).and_then(|r| r.get(start..start + end - first))
                        .is_none_or(|old| differs(&new[..first], core::iter::repeat(old[0])) || differs(&new[end..], core::iter::repeat(old[old.len() - 1])))
                })
            } else {
                (0..first).chain(end..line).any(|i| {
                    ctx.row(base + i.clamp(first, end - 1) - GATHER_HALF - ctx.y_origin).and_then(|r| r.get(x..x + real))
                        .is_none_or(|old| differs(&window[i * lines..i * lines + real], old.iter().copied()))
                })
            };
            if changed_outside { return Err(DeblockError::Workspace); }
            if PASS == 0 {
                let start = base + first - GATHER_HALF;
                for (lane, samples) in window.chunks_exact(line).take(real).enumerate() {
                    ctx.row_mut(y + lane - ctx.y_origin).and_then(|r| r.get_mut(start..start + end - first)).ok_or(DeblockError::Workspace)?.copy_from_slice(&samples[first..end]);
                }
            } else {
                for (i, samples) in window.chunks_exact(lines).enumerate().take(end).skip(first) {
                    ctx.row_mut(base + i - GATHER_HALF - ctx.y_origin).and_then(|r| r.get_mut(x..x + real)).ok_or(DeblockError::Workspace)?.copy_from_slice(&samples[..real]);
                }
            }
            Ok(())
        };
    }
}

#[cfg(test)]
#[path = "strength_tests.rs"]
mod strength_tests;

#[cfg(test)]
fn measure_decisions<S: Simd, const PLANE: usize, const PASS: usize>(
    simd: S,
    selected: (
        splot_core::simd::SimdPolicy,
        splot_core::simd::ResolvedBackend,
    ),
    count: usize,
) {
    use crate::kernel_timing::{KernelSource, fingerprint};
    use std::hint::black_box;

    let plane = if PLANE == 0 { "luma" } else { "chroma" };
    let pass = if PASS == 0 { "vertical" } else { "horizontal" };
    let suffix = if count == 16 { "" } else { "/partial" };
    let label = format!("deblock/decide-{plane}-{pass}/16{suffix}");
    let lanes = |bias: u16| core::array::from_fn::<_, GROUP, _>(|i| (i as u16 * 97 + bias) & 255);
    let side = |bias: u16| {
        let keys = lanes(bias);
        let info: [u16; GROUP] = core::array::from_fn(|i| {
            let info = lanes(bias + 4)[i] | COVERED;
            if count < GROUP && i % 4 == 0 {
                info & !COVERED
            } else {
                info
            }
        });
        (
            keys,
            info,
            Side {
                keys: u16x16::from_slice(simd, &keys),
                info: u16x16::from_slice(simd, &info),
                qindex: u16x16::from_slice(simd, &lanes(bias + 12)),
            },
        )
    };
    let (curr_keys, curr_info, curr) = side(13);
    let (prev_keys, prev_info, prev) = side(21);
    let control: [u16; GROUP] = core::array::from_fn(|i| {
        if count == GROUP {
            4
        } else {
            match i % 3 {
                0 => 4 | SB_EDGE,
                1 => 4 | NO_FILTER,
                _ => 4,
            }
        }
    });
    let controls = u16x16::from_slice(simd, &control);
    let valid = u16x16::from_fn(simd, |i| i as u16).simd_lt(u16x16::splat(simd, count as u16));
    let strength_values = [21u16, 7, 17, 5];
    let strengths = strength_values.map(|v| u16x16::splat(simd, v));
    let resolved = selected.1;
    let descriptor = format!(
        r#"{{"version":1,"operation":"deblock.decide","plane":"{plane}","pass":"{pass}","shape":[16],"valid_lanes":{count},"units":"edge cells","pattern":"linear-97","samples_per_call":{count},"parity":true}}"#
    );
    let id = format!(
        "deblock.decide.{plane}.{pass}.{}",
        resolved.backend().kind()
    );
    crate::test_support::check_kernel(
        &label,
        &descriptor,
        fingerprint(
            curr_keys
                .iter()
                .chain(&curr_info)
                .chain(&lanes(25))
                .chain(&prev_keys)
                .chain(&prev_info)
                .chain(&lanes(33))
                .chain(&control)
                .chain(&strength_values)
                .flat_map(|x| x.to_le_bytes())
                .chain((count as u16).to_le_bytes()),
        ),
        (
            &id,
            KernelSource::generic(resolved.backend().kind().as_str()),
            false,
        ),
        &mut (),
        |()| {
            decide_lanes::<_, PLANE, PASS>(
                simd,
                black_box((curr, prev)),
                black_box(strengths),
                black_box(controls),
                black_box(valid),
            )
        },
        |(), (result, uncovered)| {
            let mut expected = [[0; GROUP]; 4];
            for i in 0..count {
                let edge = if PASS == 0 { EDGE_V } else { EDGE_H };
                if curr_keys[i] == prev_keys[i]
                    || (curr_info[i] & SKIP != 0 && curr_info[i] & edge == 0)
                    || control[i] & NO_FILTER != 0
                {
                    continue;
                }
                let size = |info: u16| ((info >> (3 * PASS)) & 7).min(control[i] & 255);
                let dim = 4 << size(curr_info[i]).min(size(prev_info[i])).saturating_sub(1);
                let (neg, pos) =
                    deblock_filter_max_width(dim, PLANE != 0, control[i] & SB_EDGE != 0);
                expected[0][i] = 19;
                expected[1][i] = 6;
                expected[2][i] = (neg as u16) << 8 | pos as u16;
                expected[3][i] = u16::from(prev_info[i] & LOSSLESS != 0)
                    + 2 * u16::from(curr_info[i] & LOSSLESS != 0);
            }
            assert_eq!(
                uncovered,
                (0..count).any(|i| curr_info[i] & prev_info[i] & COVERED == 0),
                "{label}"
            );
            assert_eq!(result.map(SimdBase::to_array), expected, "{label}");
        },
    );
}

#[cfg(test)]
#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_edge_decisions() {
    let selected = crate::kernel_backend::policy_and_backend();
    splot_core::with_simd!(selected.1.backend(),simd=>{
        for count in [16,9] {
            measure_decisions::<_,0,0>(simd,selected,count);
            measure_decisions::<_,0,1>(simd,selected,count);
            measure_decisions::<_,1,0>(simd,selected,count);
            measure_decisions::<_,1,1>(simd,selected,count);
        }
    });
}
