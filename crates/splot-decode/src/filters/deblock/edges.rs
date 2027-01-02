// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_recon::{
    BitDepth, DeblockEdge, ReconSample, deblock_filter_max_width, deblock_horizontal_edges_with,
    deblock_vertical_edge_band_with, deblock_vertical_edges_with,
};

use fearless_simd::{Simd, mask16x16, prelude::*, u8x32, u16x16};

use super::facts::{
    COVERED, EDGE_H, EDGE_V, LOSSLESS, PlaneFacts, SKIP, SUB_H, SUB_V, TX_H, TX_V, padded_stride,
};
use super::{
    DeblockError, GATHER_HALF, MI_SIZE, PlaneCtx, PlanePass, SB_SIZE, StrengthCache, starts_tile,
};

type ControlKey = (usize, usize, usize, (usize, usize), bool);
const SB_EDGE: u16 = 1 << 8;
const NO_FILTER: u16 = 1 << 9;
const REPEATS: u16 = !(EDGE_H | SUB_H | TX_H | 7 << 3);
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
        controls: [(Vec<u16>, ControlKey); 2], marks: Vec<u16>, pub(super) live: Vec<bool>,
        strengths: [Option<Box<StrengthCache>>; 3],
    }
    pub(super) struct PassGeometry['a] {
        pub(super) mi_rows: usize, pub(super) mi_cols: usize, pub(super) tile_starts: Option<&'a [u32]>,
        pub(super) disable_loopfilters_across_tiles: bool, pub(super) width: usize, pub(super) height: usize,
    }
    #[derive(Clone, Copy)]
    struct Side[S: Simd] { info: u16x16<S>, qindex: u16x16<S> }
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
    fn decide_lanes[S: Simd, const CHROMA: bool, const PASS: usize](
        simd: S, (curr, prev): (Side<S>, Side<S>), [curr_q, curr_side, prev_q, prev_side]: [u16x16<S>; 4],
        control: u16x16<S>, valid: mask16x16<S>,
    ) -> ([u16x16<S>; 4], bool) => {
        let splat = |v: u16| u16x16::splat(simd, v);
        let zero = splat(0);
        let set = |v: u16x16<S>, bit: u16| (v & bit).simd_eq(splat(bit));
        let uncovered = !(set(curr.info, COVERED) & set(prev.info, COVERED)) & valid;
        let (tx_edge, block_edge, sub_edge) = if PASS == 0 { (TX_V, EDGE_V, SUB_V) } else { (TX_H, EDGE_H, SUB_H) };
        let (same, sub) = (!set(curr.info, tx_edge), set(curr.info, sub_edge));
        let skipped = (curr.info & (block_edge | sub_edge | SKIP)).simd_eq(splat(SKIP));
        let strong = |q: u16x16<S>, side: u16x16<S>| !(q.simd_eq(zero) | side.simd_eq(zero));
        let code = |info: u16x16<S>| (info >> (3 * PASS as u32)) & 7;
        let size = code(curr.info).min(code(prev.info)).min(control & 0xff);
        let table = u8x32::from_slice(simd, &WIDTHS[usize::from(CHROMA)]);
        let widths = simd.swizzle_dyn_within_blocks_u8x32(table, (size * 0x0101 + ((control & SB_EDGE) << 3)).bitcast::<u8x32<S>>());
        let combine = |c: u16x16<S>, p: u16x16<S>| { let sum = c + p; simd.select_u16x16(c.min(p).simd_eq(zero), sum, (sum + 1) >> 1) };
        let weaken = |v: u16x16<S>| simd.select_u16x16(same, v >> 3, v);
        let (q_thr, side) = (weaken(combine(curr_q, prev_q)), weaken(combine(curr_side, prev_side)));
        let apply = !((same & !sub) | skipped | set(control, NO_FILTER))
            & (strong(curr_q, curr_side) | strong(prev_q, prev_side)) & strong(q_thr, side) & valid;
        let lossless = |info: u16x16<S>| (info & LOSSLESS) >> 7;
        let keep = |v: u16x16<S>| simd.select_u16x16(apply, v, zero);
        ([keep(q_thr), keep(side), keep(widths.bitcast::<u16x16<S>>()), keep(lossless(prev.info) | lossless(curr.info) << 1)], uncovered.any_true())
    };
    fn fill_live_from_marks[S: Simd](simd: S, live: &mut [bool], marks: &[u16]) => splot_core::in_scope!(simd, {
        let (len, zero) = (live.len().min(marks.len()), u16x16::splat(simd, 0));
        let scatter = |dst: &mut [bool], bits: u16| for (i, d) in dst.iter_mut().enumerate() { *d = (bits >> i) & 1 != 0; };
        let ((dst_chunks, dst_tail), (src_chunks, src_tail)) = (live[..len].as_chunks_mut::<16>(), marks[..len].as_chunks::<16>());
        for (dst, src) in dst_chunks.iter_mut().zip(src_chunks) {
            match u16x16::from_slice(simd, src).simd_ne(zero).to_bitmask() as u16 { 0 => dst.fill(false), u16::MAX => dst.fill(true), bits => scatter(dst, bits) }
        }
        if !dst_tail.is_empty() {
            let mut pad = [0u16; 16]; pad[..src_tail.len()].copy_from_slice(src_tail);
            scatter(dst_tail, u16x16::simd_from(simd, pad).simd_ne(zero).to_bitmask() as u16);
        }
    });
    const fn size_code(size: u32) -> u32 => match size.checked_ilog2() { Some(log) => log.saturating_sub(1), None => 0 };
    fn differs[T: ReconSample](new: &[T], old: impl IntoIterator<Item = T>) -> bool =>
        new.iter().zip(old).fold(0, |diff, (new, old)| diff | (new.to_u16() ^ old.to_u16())) != 0;
}

impl PassEdges {
    def_fns! {
        pub(super) fn has_storage(&self) -> bool =>
            self.edges.capacity() != 0 || self.controls.iter().any(|c| c.0.capacity() != 0)
                || self.marks.capacity() != 0 || self.live.capacity() != 0;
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
        pub(super) fn build(&mut self, backend: splot_core::simd::SimdBackend, facts: &PlaneFacts, plane_pass: &PlanePass, geometry: &PassGeometry<'_>) -> Result<(), DeblockError> =>
            match (plane_pass.plane, plane_pass.pass) {
                (0, 0) => self.build_specialized::<false, 0>(backend, facts, plane_pass, geometry),
                (0, _) => self.build_specialized::<false, 1>(backend, facts, plane_pass, geometry),
                (_, 0) => self.build_specialized::<true, 0>(backend, facts, plane_pass, geometry),
                _ => self.build_specialized::<true, 1>(backend, facts, plane_pass, geometry),
            };
        fn build_specialized[const CHROMA: bool, const PASS: usize](&mut self, backend: splot_core::simd::SimdBackend, facts: &PlaneFacts, plane_pass: &PlanePass, geometry: &PassGeometry<'_>) -> Result<(), DeblockError> => {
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
            let mut strengths = self.strengths[plane_pass.plane].take().unwrap_or_else(|| Box::new(StrengthCache::new(qd, df, bd)));
            strengths.prepare(qd, df, bd);
            let result = self.build_from_facts::<CHROMA, PASS>(backend, facts, plane_pass, geometry, first, &strengths);
            self.strengths[plane_pass.plane] = Some(strengths);
            result
        };
        fn build_from_facts[const CHROMA: bool, const PASS: usize](&mut self, backend: splot_core::simd::SimdBackend, facts: &PlaneFacts, plane_pass: &PlanePass, geometry: &PassGeometry<'_>, first: usize, cache: &StrengthCache) -> Result<(), DeblockError> => {
            let (sub_x, mut strengths, (rows, cols, stride)) = (plane_pass.plane_sub_x, Strengths::new(cache), (self.rows, self.cols, self.stride));
            let (reach, disable) = (if CHROMA { 8 } else { 16 }, geometry.disable_loopfilters_across_tiles);
            let no_edge = if PASS == 0 { TX_V | SUB_V } else { TX_H | SUB_H };
            let control = |near: bool, sb_edge: bool, tile: bool| {
                size_code(if near { reach as u32 } else { 64 }) as u16 | if sb_edge || tile { SB_EDGE } else { 0 } | if tile && disable { NO_FILTER } else { 0 }
            };
            if PASS == 0 {
                let tiles = geometry.tile_starts.map_or((0, 0), |s| (s.as_ptr() as usize, s.len()));
                let key = (stride, geometry.width, sub_x, tiles, disable);
                let (controls, laid_out) = &mut self.controls[usize::from(CHROMA)];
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
                    if PASS == 1 && (0..span).step_by(GROUP).all(|at| {
                        let load = |w: &[u16]| u16x16::from_slice(simd, &w[at..at + GROUP]);
                        let valid = lane.simd_lt(u16x16::splat(simd, (cols - at).min(GROUP) as u16));
                        let clean = (load(curr[0]) & (load(prev[0]) | TX_H | SUB_H) & (COVERED | TX_H | SUB_H)).simd_eq(u16x16::splat(simd, COVERED));
                        !(!clean & valid).any_true()
                    }) { continue; }
                    let row_control = u16x16::splat(simd, if PASS == 1 {
                        control(cell_row * MI_SIZE + reach > geometry.height, (r * MI_SIZE).is_multiple_of(SB_SIZE), false)
                            | if starts_tile(geometry.tile_starts, r) && disable { NO_FILTER } else { 0 }
                    } else { 0 });
                    let out = row_index * stride;
                    self.edges[out] = DeblockEdge::NONE;
                    let mut row_marks = u16x16::splat(simd, 0);
                    let controls = if PASS == 0 { self.controls[usize::from(CHROMA)].0.get(offset..offset + span) } else { Some(&[][..]) };
                    let marks = if PASS == 0 { self.marks.get_mut(offset..offset + span) } else { Some(&mut [][..]) };
                    let mut same_left = false;
                    let above = if PASS == 0 && row_index > 0 && span != 0 {
                        let above = facts.row(cell_row - 1, 0, span + offset).ok_or_else(uncovered)?;
                        let first_cell = |[i, q]: [&[u16]; 2]| (i[0] & REPEATS, q[0]);
                        same_left = first_cell(above) == first_cell(prev);
                        Some(above.map(|w| w[offset..].as_chunks::<GROUP>().0))
                    } else { None };
                    let (done, rest) = self.edges.split_at_mut(out);
                    let above_edges = done.get(out.saturating_sub(stride) + offset..).unwrap_or_default();
                    let (Some(controls), Some(marks), Some(edges)) = (controls, marks, rest.get_mut(offset..offset + span)) else { return Err(DeblockError::Workspace); };
                    for (group, at) in (0..span).step_by(GROUP).enumerate() {
                        let lanes = at..at + GROUP;
                        let side = |[i, q]: [&[u16]; 2]| Side { info: u16x16::from_slice(simd, &i[lanes.clone()]), qindex: u16x16::from_slice(simd, &q[lanes.clone()]) };
                        let curr = side(curr);
                        if let Some(above) = above {
                            let [i, q] = above.map(|w| u16x16::from_slice(simd, &w[group]));
                            let same = ((curr.info ^ i) & REPEATS | (curr.qindex ^ q)).bitcast::<u8x32<_>>().simd_eq(0).to_bitmask();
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
                        if (sides.0.info & no_edge).simd_eq(u16x16::splat(simd, 0)).all_true() {
                            let covered = |info: u16x16<_>| (info & COVERED).simd_eq(u16x16::splat(simd, COVERED));
                            if (!(covered(sides.0.info) & covered(sides.1.info)) & valid).any_true() { return Err(uncovered()); }
                            edges[lanes].fill(DeblockEdge::NONE);
                            continue;
                        }
                        let (words, uncovered_lane) = decide_lanes::<_, CHROMA, PASS>(simd, sides, strengths.of(simd, sides.0.qindex, sides.1.qindex), control, valid);
                        if uncovered_lane { return Err(uncovered()); }
                        DeblockEdge::from_words(simd, words, edges.get_mut(lanes.clone()).and_then(|o| o.try_into().ok()).ok_or(DeblockError::Workspace)?);
                        if PASS == 0 { let m = &mut marks[lanes]; (u16x16::from_slice(simd, m) | words[0]).store_slice(m); } else { row_marks |= words[0]; }
                    }
                    if PASS == 1 { self.live[row_index] = !row_marks.simd_eq(u16x16::splat(simd, 0)).all_true(); }
                }
                if PASS == 0 { fill_live_from_marks(simd, &mut self.live, &self.marks); }
                Ok::<(), DeblockError>(())
            })?;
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
#[path = "sub_pu_tests.rs"]
mod sub_pu_tests;

#[cfg(test)]
mod edge_timing_tests {
    use super::*;
    macro_rules! t_items { ($($i:item)*) => { $($i)* }; }
    t_items! {
    pub(super) fn measure_decisions<S: Simd, const CHROMA: bool, const PASS: usize>(simd: S, selected: (splot_core::simd::SimdPolicy, splot_core::simd::SimdBackend), count: usize) {
        use crate::kernel_timing::{KernelSource, fingerprint};
        use std::hint::black_box;
        let (plane, pass) = (if CHROMA { "chroma" } else { "luma" }, if PASS == 0 { "vertical" } else { "horizontal" });
        let label = format!("deblock/decide-{plane}-{pass}/16{}", if count == 16 { "" } else { "/partial" });
        let lanes = |bias: u16| core::array::from_fn::<_, GROUP, _>(|i| (i as u16 * 97 + bias) & 255);
        let side = |bias: u16, edges: u16| {
            let info: [u16; GROUP] = core::array::from_fn(|i| { let v = lanes(bias + 4)[i] | COVERED | if i % 5 == 0 { 0 } else { edges }; if count < GROUP && i % 4 == 0 { v & !COVERED } else { v } });
            (info, Side { info: u16x16::from_slice(simd, &info), qindex: u16x16::from_slice(simd, &lanes(bias + 12)) })
        };
        let ((curr_info, curr), (prev_info, prev)) = (side(13, TX_V | TX_H), side(21, 0));
        let control: [u16; GROUP] = core::array::from_fn(|i| if count == GROUP { 4 } else { match i % 3 { 0 => 4 | SB_EDGE, 1 => 4 | NO_FILTER, _ => 4 } });
        let (controls, valid) = (u16x16::from_slice(simd, &control), u16x16::from_fn(simd, |i| i as u16).simd_lt(u16x16::splat(simd, count as u16)));
        let strength_values = [21u16, 7, 17, 5];
        let (strengths, resolved) = (strength_values.map(|v| u16x16::splat(simd, v)), selected.1);
        let descriptor = format!(r#"{{"version":1,"operation":"deblock.decide","plane":"{plane}","pass":"{pass}","shape":[16],"valid_lanes":{count},"units":"edge cells","pattern":"linear-97","samples_per_call":{count},"parity":true}}"#);
        let id = format!("deblock.decide.{plane}.{pass}.{}", resolved.without_avx512().kind());
        let fp = fingerprint(curr_info.iter().chain(&lanes(25)).chain(&prev_info).chain(&lanes(33)).chain(&control).chain(&strength_values).flat_map(|x| x.to_le_bytes()).chain((count as u16).to_le_bytes()));
        crate::test_support::check_kernel(
            &label, &descriptor, fp, (&id, KernelSource::generic(resolved.without_avx512().kind().as_str()), false), &mut (),
            |()| decide_lanes::<_, CHROMA, PASS>(simd, black_box((curr, prev)), black_box(strengths), black_box(controls), black_box(valid)),
            |(), (result, uncovered)| {
                let mut expected = [[0; GROUP]; 4];
                for i in 0..count {
                    let (edge, tx) = if PASS == 0 { (EDGE_V, TX_V) } else { (EDGE_H, TX_H) };
                    if curr_info[i] & tx == 0 || (curr_info[i] & SKIP != 0 && curr_info[i] & edge == 0) || control[i] & NO_FILTER != 0 { continue; }
                    let size = |info: u16| ((info >> (3 * PASS)) & 7).min(control[i] & 255);
                    let dim = 4 << size(curr_info[i]).min(size(prev_info[i])).saturating_sub(1);
                    let (neg, pos) = deblock_filter_max_width(dim, CHROMA, control[i] & SB_EDGE != 0);
                    (expected[0][i], expected[1][i], expected[2][i]) = (19, 6, (neg as u16) << 8 | pos as u16);
                    expected[3][i] = u16::from(prev_info[i] & LOSSLESS != 0) + 2 * u16::from(curr_info[i] & LOSSLESS != 0);
                }
                assert_eq!(uncovered, (0..count).any(|i| curr_info[i] & prev_info[i] & COVERED == 0), "{label}");
                assert_eq!(result.map(SimdBase::to_array), expected, "{label}");
            },
        );
    }
    }
}

#[cfg(test)]
#[test]
fn live_mask_from_marks_matches_scalar_oracle() {
    let lens = [0usize, 1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 31, 32, 33, 65];
    for backend in crate::test_support::test_backends() {
        for &len in &lens {
            let mut cases: Vec<Vec<u16>> = vec![
                vec![0; len],
                vec![u16::MAX; len],
                vec![1; len],
                (0..len)
                    .map(|i| if i & 1 == 0 { 0 } else { 0x8000 })
                    .collect(),
                (0..len)
                    .map(|i| {
                        if i % 5 == 0 {
                            0
                        } else {
                            (i as u16).wrapping_mul(257) | 1
                        }
                    })
                    .collect(),
            ];
            for pos in (0..len).step_by((len / 4).max(1)) {
                let mut single = vec![0u16; len];
                single[pos] = 1 << (pos % 16);
                cases.push(single);
            }
            for marks in &cases {
                let mut live = vec![true; len + 3];
                splot_core::with_simd!(backend, simd => fill_live_from_marks(simd, &mut live[..len], marks));
                assert_eq!(
                    &live[..len],
                    &marks.iter().map(|&m| m != 0).collect::<Vec<_>>()[..]
                );
                assert_eq!(&live[len..], &[true; 3]);
            }
        }
    }
}

#[cfg(test)]
#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_edge_decisions() {
    let selected = crate::kernel_backend::policy_and_backend();
    splot_core::with_simd!(selected.1, simd => {
        for count in [16, 9] {
            edge_timing_tests::measure_decisions::<_, false, 0>(simd, selected, count);
            edge_timing_tests::measure_decisions::<_, false, 1>(simd, selected, count);
            edge_timing_tests::measure_decisions::<_, true, 0>(simd, selected, count);
            edge_timing_tests::measure_decisions::<_, true, 1>(simd, selected, count);
        }
    });
}
