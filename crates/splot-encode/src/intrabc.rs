// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Intra block copy search: a table of the 8x8 block hashes of the luma
//! source finds earlier copies of a leaf, and a +-4 sample search refines
//! the closest one.

use std::sync::OnceLock;

use crate::encoder_syntax::{
    EncoderSyntaxError, IntraTileSyntax, IntrabcModes, IntrabcVectors, LeafBlock,
    MV_PRECISION_EIGHTH_PEL, MotionVector, coded_difference,
};

use crate::intra_frame::SourceResidualCoder;
use crate::kernels::{BlockDims, kernels};
use crate::rd::coeff_rate::RateSink;
use crate::rd::{Bits, Lambda, RdCost};
use crate::screen::{hash_col_4, hash_row_4, uniform_factor_8x8};
use crate::tile_writer::{LeafChoice, Result};
use splot_decode::codec_shared::filters::wienerns_lr::intrabc_ref_mv_stack::IntrabcRefMvs;
use splot_recon::{
    BitDepth, InterpolationFilter, PlaneSlice, SubpelPredictParams, subpel_predict_block_into_with,
};

/// The side of the hashed blocks.
const SIDE: usize = 8;
const SMALL_SIDE: usize = 4;
/// The most accepted earlier positions with the leaf's hash that are priced.
const MAX_CANDIDATES: usize = 32;
/// The most earlier positions with the leaf's hash that are looked at; the
/// closest ones are often within the IntraBC delay.
const MAX_SCAN: usize = 1024;
const MAX_CANDIDATES_COARSE: usize = 16;
const MAX_SCAN_COARSE: usize = 256;
/// The bits of four screen clips do not improve with more positions.
const MAX_EXACT_SCAN: usize = 32;
const SUB_MAX_CANDIDATES: usize = 12;
const SUB_MAX_SCAN: usize = 256;
/// The refinement reach around the best hashed copy, in samples.
const REFINE: i64 = 4;
/// The half-sample and quarter-sample steps of [`refine_quarter`], in 1/8
/// samples.
const SUBPEL_STEPS: [i32; 2] = [4, 2];
/// The 8 neighbours of a vector, `[row, col]`.
const NEIGHBOURS: [[i32; 2]; 8] = [
    [-1, -1],
    [-1, 0],
    [-1, 1],
    [0, -1],
    [0, 1],
    [1, -1],
    [1, 0],
    [1, 1],
];

/// The previous position with the same hash in decode order: superblocks of
/// `sb` samples in raster order, and the positions of each in raster order.
/// A copy source can be lower than its block in the superblocks to the left.
fn build_prev(hashes: &[u32], columns: usize, sb: usize) -> Vec<u32> {
    let mut prev = vec![u32::MAX; hashes.len()];
    if !hashes.is_empty() {
        let cap = (hashes.len() * 2).next_power_of_two().max(16);
        let mut heads = vec![(0u32, u32::MAX); cap];
        let rows = hashes.len() / columns;
        for sb_y in (0..rows).step_by(sb) {
            for sb_x in (0..columns).step_by(sb) {
                for y in sb_y..rows.min(sb_y + sb) {
                    for at in y * columns + sb_x..y * columns + columns.min(sb_x + sb) {
                        if let Some(last) = insert_head(&mut heads, hashes[at], at as u32) {
                            prev[at] = last;
                        }
                    }
                }
            }
        }
    }
    prev
}

/// The 8x8 and 4x4 block hashes of one luma plane, linked to earlier equal-hash positions.
pub(crate) struct BvSearch {
    /// Positions per row of `prev`: `width - 7`.
    columns: usize,
    rows: usize,
    width: usize,
    height: usize,
    sb: usize,
    hashes8: Vec<u32>,
    uniform8: u32,
    /// Previous position with the same 8x8 hash ([`build_prev`]), or `u32::MAX`.
    prev: Vec<u32>,
    columns4: usize,
    rows4: usize,
    prev4: OnceLock<Vec<u32>>,
    prev8_coarse: OnceLock<Vec<u32>>,
    prev4_coarse: OnceLock<Vec<u32>>,
    prev8_grad: OnceLock<Vec<u32>>,
    prev4_grad: OnceLock<Vec<u32>>,
}

impl BvSearch {
    /// The hashes of every 8x8 block of the `width x height` plane
    /// `luma` with stride `stride`, coded in superblocks of `sb` samples; 4x4
    /// hashes are built lazily on demand.
    pub(crate) fn new(
        luma: &[u16],
        stride: usize,
        (width, height): (usize, usize),
        sb: usize,
    ) -> Self {
        let columns = (width + 1).saturating_sub(SIDE);
        let rows = (height + 1).saturating_sub(SIDE);
        let mut hashes8 = vec![0u32; columns * rows];
        if !hashes8.is_empty() {
            let mut row_hashes = vec![0u32; columns * SIDE];
            let slot = |y: usize| {
                let start = y % SIDE * columns;
                start..start + columns
            };
            for y in 0..height {
                let out = &mut row_hashes[slot(y)];
                if let Some(row) = luma.get(y * stride..y * stride + width) {
                    kernels().row_hashes(row, out);
                } else {
                    out.fill(0);
                }
                if y + 1 >= SIDE {
                    let top = y + 1 - SIDE;
                    let run = |j| &row_hashes[slot(top + j)];
                    kernels().column_hashes(
                        core::array::from_fn(run),
                        &mut hashes8[top * columns..][..columns],
                    );
                }
            }
        }
        let columns4 = (width + 1).saturating_sub(SMALL_SIDE);
        let rows4 = (height + 1).saturating_sub(SMALL_SIDE);
        let prev = build_prev(&hashes8, columns, sb);
        Self {
            columns,
            rows,
            width,
            height,
            sb,
            hashes8,
            uniform8: uniform_factor_8x8(),
            prev,
            columns4,
            rows4,
            prev4: OnceLock::new(),
            prev8_coarse: OnceLock::new(),
            prev4_coarse: OnceLock::new(),
            prev8_grad: OnceLock::new(),
            prev4_grad: OnceLock::new(),
        }
    }

    /// Whether an earlier 8x8 block in decode order has the hash of the one at
    /// `(x, y)`.
    pub(crate) fn has_copy(&self, x: usize, y: usize) -> bool {
        let prev = self.prev.get(y * self.columns + x);
        x < self.columns && prev.is_some_and(|&prev| prev != u32::MAX)
    }

    /// Whether the `w x h` luma block at `(x, y)` has an exact copy with a vector
    /// that `valid` accepts, among the [`MAX_EXACT_SCAN`] closest earlier
    /// positions with the hash of its first cell of more than one value.
    pub(crate) fn has_exact_copy(
        &self,
        plane: (&[u16], usize),
        (x, y, w, h): (usize, usize, usize, usize),
        valid: impl Fn([i32; 2]) -> bool,
    ) -> bool {
        let small = w.min(h) < SIDE;
        let (side, prev, columns) = if small {
            let prev = self.ensure_prev4(plane.0, plane.1);
            (SMALL_SIDE, prev, self.columns4)
        } else {
            (SIDE, &self.prev[..], self.columns)
        };
        let cells = (0..w * h / side).step_by(side);
        let mut cells = cells.map(|i| (x + i % w, y + i / w * side));
        let new =
            |(x, y): (usize, usize)| prev.get(y * columns + x).is_none_or(|&at| at == u32::MAX);
        if x + w > self.width || cells.clone().any(new) {
            return false;
        }
        let cost = |dy, dx| copy_cost(plane, (x, y, w, h), &valid, (dy, dx));
        let limits = (MAX_EXACT_SCAN, MAX_EXACT_SCAN, 0);
        let score = |_, sse| u128::from(sse);
        cells
            .find(|&cell| !self.is_uniform(plane, cell, small))
            .is_some_and(|cell| {
                Self::scan_chain_rd(prev, columns, cell, limits, &cost, &score, &mut None)
            })
    }

    fn build_coarse_prev<const S: usize>(
        &self,
        luma: &[u16],
        stride: usize,
        shift: u32,
    ) -> Vec<u32> {
        let cols = (self.width + 1).saturating_sub(S);
        let rows = (self.height + 1).saturating_sub(S);
        let mut hashes = vec![0u32; cols * rows];
        if !hashes.is_empty() {
            let mut row_hashes = vec![0u32; cols * S];
            let slot = |y: usize| {
                let start = y % S * cols;
                start..start + cols
            };
            for y in 0..self.height {
                let out = &mut row_hashes[slot(y)];
                if let Some(row) = luma.get(y * stride..y * stride + self.width) {
                    for (x, dst) in out[..cols].iter_mut().enumerate() {
                        let mut h = 0u32;
                        for &v in &row[x..x + S] {
                            h = h.wrapping_mul(0x9E37_79B1) ^ u32::from(v >> shift);
                        }
                        *dst = h;
                    }
                } else {
                    out.fill(0);
                }
                if y + 1 >= S {
                    let top = y + 1 - S;
                    for x in 0..cols {
                        let mut h = 0u32;
                        for j in 0..S {
                            h = h.wrapping_mul(0x85EB_CA77) ^ row_hashes[(top + j) % S * cols + x];
                        }
                        hashes[top * cols + x] = h;
                    }
                }
            }
        }
        build_prev(&hashes, cols, self.sb)
    }

    fn ensure_prev8_coarse(&self, luma: &[u16], stride: usize, shift: u32) -> &[u32] {
        self.prev8_coarse
            .get_or_init(|| self.build_coarse_prev::<SIDE>(luma, stride, shift))
    }

    fn ensure_prev4_coarse(&self, luma: &[u16], stride: usize, shift: u32) -> &[u32] {
        self.prev4_coarse
            .get_or_init(|| self.build_coarse_prev::<SMALL_SIDE>(luma, stride, shift))
    }

    fn build_grad_prev<const S: usize>(&self, luma: &[u16], stride: usize, shift: u32) -> Vec<u32> {
        let cols = (self.width + 1).saturating_sub(S);
        let rows = (self.height + 1).saturating_sub(S);
        let mut hashes = vec![0u32; cols * rows];
        if !hashes.is_empty() {
            let mut dx_rows = vec![0u32; cols * S];
            let mut dy_rows = vec![0u32; cols * S];
            let slot = |y: usize| {
                let start = y % S * cols;
                start..start + cols
            };
            for y in 0..self.height {
                let cur = luma.get(y * stride..y * stride + self.width);
                let prev = y
                    .checked_sub(1)
                    .and_then(|py| luma.get(py * stride..py * stride + self.width));
                let dx_out = &mut dx_rows[slot(y)];
                let dy_out = &mut dy_rows[slot(y)];
                if let Some(row) = cur {
                    let step = 1i32 << shift;
                    for x in 0..cols {
                        let mut hx = 0u32;
                        for k in 1..S {
                            let d = (i32::from(row[x + k]) - i32::from(row[x + k - 1])) / step;
                            hx = hx.wrapping_mul(0x9E37_79B1) ^ (d as u32);
                        }
                        dx_out[x] = hx;
                        let mut hy = 0u32;
                        if let Some(prow) = prev {
                            for k in 0..S {
                                let d = (i32::from(row[x + k]) - i32::from(prow[x + k])) / step;
                                hy = hy.wrapping_mul(0x9E37_79B1) ^ (d as u32);
                            }
                        }
                        dy_out[x] = hy;
                    }
                } else {
                    dx_out.fill(0);
                    dy_out.fill(0);
                }
                if y + 1 >= S {
                    let top = y + 1 - S;
                    for x in 0..cols {
                        let mut h = dx_rows[top % S * cols + x];
                        for j in 1..S {
                            let r = (top + j) % S * cols + x;
                            h = h.wrapping_mul(0x85EB_CA77) ^ dx_rows[r];
                            h = h.wrapping_mul(0xC2B2_AE35) ^ dy_rows[r];
                        }
                        hashes[top * cols + x] = h;
                    }
                }
            }
        }
        build_prev(&hashes, cols, self.sb)
    }

    fn ensure_prev8_grad(&self, luma: &[u16], stride: usize, shift: u32) -> &[u32] {
        self.prev8_grad
            .get_or_init(|| self.build_grad_prev::<SIDE>(luma, stride, shift))
    }

    fn ensure_prev4_grad(&self, luma: &[u16], stride: usize, shift: u32) -> &[u32] {
        self.prev4_grad
            .get_or_init(|| self.build_grad_prev::<SMALL_SIDE>(luma, stride, shift))
    }

    fn ensure_prev4(&self, luma: &[u16], stride: usize) -> &[u32] {
        self.prev4.get_or_init(|| {
            let mut hashes4 = vec![0u32; self.columns4 * self.rows4];
            if !hashes4.is_empty() {
                let mut row_hashes4 = vec![0u32; self.columns4 * SMALL_SIDE];
                let slot4 = |y: usize| {
                    let start = y % SMALL_SIDE * self.columns4;
                    start..start + self.columns4
                };
                for y in 0..self.height {
                    let out = &mut row_hashes4[slot4(y)];
                    if let Some(row) = luma.get(y * stride..y * stride + self.width) {
                        hash_row_4(row, out);
                    } else {
                        out.fill(0);
                    }
                    if y + 1 >= SMALL_SIDE {
                        let top = y + 1 - SMALL_SIDE;
                        let run = |j| &row_hashes4[slot4(top + j)];
                        hash_col_4(
                            core::array::from_fn(run),
                            &mut hashes4[top * self.columns4..][..self.columns4],
                        );
                    }
                }
            }
            build_prev(&hashes4, self.columns4, self.sb)
        })
    }

    fn is_uniform(
        &self,
        (luma, stride): (&[u16], usize),
        (ax, ay): (usize, usize),
        small: bool,
    ) -> bool {
        let Some(&sample) = luma.get(ay * stride + ax) else {
            return false;
        };
        if small {
            if ax >= self.columns4 || ay >= self.rows4 {
                return false;
            }
            for r in 0..SMALL_SIDE {
                let Some(row) = luma
                    .get((ay + r) * stride + ax..)
                    .and_then(|s| s.get(..SMALL_SIDE))
                else {
                    return false;
                };
                if row.iter().any(|&v| v != sample) {
                    return false;
                }
            }
            true
        } else {
            self.hashes8
                .get(ay * self.columns + ax)
                .is_some_and(|&h| h == u32::from(sample).wrapping_mul(self.uniform8))
        }
    }

    fn scan_chain_rd(
        prev: &[u32],
        cols: usize,
        (ax, ay): (usize, usize),
        (max_scan, max_cand, min_score): (usize, usize, u128),
        cost: &impl Fn(i64, i64) -> Option<([i32; 2], u64)>,
        score: &impl Fn([i32; 2], u64) -> u128,
        best: &mut Option<([i32; 2], u64, u128)>,
    ) -> bool {
        let Some(&start) = prev.get(ay * cols + ax) else {
            return false;
        };
        let mut cur = start;
        let mut priced = 0;
        let mut scanned = 0;
        while cur != u32::MAX && scanned < max_scan {
            let at = cur;
            cur = prev[at as usize];
            scanned += 1;
            let (sy, sx) = ((at as usize / cols) as i64, (at as usize % cols) as i64);
            let Some((mv, sse)) = cost(sy - ay as i64, sx - ax as i64) else {
                continue;
            };
            let rd = score(mv, sse);
            if best.is_none_or(|(_, _, best_rd)| rd < best_rd) {
                *best = Some((mv, sse, rd));
                if rd <= min_score {
                    return true;
                }
            }
            priced += 1;
            if priced == max_cand {
                break;
            }
        }
        false
    }

    fn any_non_uniform(
        &self,
        (luma, stride): (&[u16], usize),
        (x, y, w, h): (usize, usize, usize, usize),
    ) -> bool {
        if w < SIDE || h < SIDE {
            for oy in (0..=h.saturating_sub(SMALL_SIDE)).step_by(SMALL_SIDE) {
                for ox in (0..=w.saturating_sub(SMALL_SIDE)).step_by(SMALL_SIDE) {
                    if !self.is_uniform((luma, stride), (x + ox, y + oy), true) {
                        return true;
                    }
                }
            }
            return false;
        }
        let step = if w.max(h) > 64 { SIDE * 2 } else { SIDE };
        for oy in (0..=h - SIDE).step_by(step) {
            for ox in (0..=w - SIDE).step_by(step) {
                if !self.is_uniform((luma, stride), (x + ox, y + oy), false) {
                    return true;
                }
            }
        }
        false
    }

    /// The whole-sample block vector `[row, col]` in 1/8 samples, and its
    /// squared error, of the copy of the `w x h` luma block at `(x, y)` with
    /// the lowest squared error over `luma` (stride `stride`) among earlier
    /// matching 8x8/4x4 sub-blocks that `valid` accepts, then every vector
    /// within [`REFINE`] samples of the best of them that `valid` accepts. A tie
    /// keeps the earlier candidate. `None` without an accepted candidate.
    pub(crate) fn search(
        &self,
        (luma, stride): (&[u16], usize),
        (x, y, w, h): (usize, usize, usize, usize),
        valid: impl Fn([i32; 2]) -> bool,
        small: bool,
    ) -> Option<([i32; 2], u64)> {
        self.search_with_score(
            (luma, stride),
            (x, y, w, h),
            &valid,
            small,
            (None, 0),
            |_, sse| u128::from(sse),
        )
    }

    /// Rate-distortion IntraBC hash search scoring candidates by SSE plus
    /// approximate BVD/DRL rate relative to `refs`.
    #[cfg(test)]
    pub(crate) fn search_rd(
        &self,
        (luma, stride): (&[u16], usize),
        (x, y, w, h): (usize, usize, usize, usize),
        valid: impl Fn([i32; 2]) -> bool,
        small: bool,
        refs: &[MotionVector],
        lambda: Lambda,
    ) -> Option<([i32; 2], u64)> {
        self.search_rd_depth(
            (luma, stride),
            (x, y, w, h),
            valid,
            small,
            refs,
            (lambda, 4),
        )
    }

    pub(crate) fn search_rd_depth(
        &self,
        (luma, stride): (&[u16], usize),
        (x, y, w, h): (usize, usize, usize, usize),
        valid: impl Fn([i32; 2]) -> bool,
        small: bool,
        refs: &[MotionVector],
        (lambda, coarse_shift): (Lambda, u32),
    ) -> Option<([i32; 2], u64)> {
        let min_score = RdCost {
            distortion: 0,
            rate: Bits::whole(4),
        }
        .cost(lambda);
        self.search_with_score(
            (luma, stride),
            (x, y, w, h),
            &valid,
            small,
            (Some(coarse_shift), min_score),
            |mv, sse| approx_bv_rd(mv, sse, refs, lambda),
        )
    }

    fn search_with_score(
        &self,
        (luma, stride): (&[u16], usize),
        (x, y, w, h): (usize, usize, usize, usize),
        valid: &impl Fn([i32; 2]) -> bool,
        small: bool,
        (coarse_shift, min_score): (Option<u32>, u128),
        score: impl Fn([i32; 2], u64) -> u128,
    ) -> Option<([i32; 2], u64)> {
        let cost = |dy: i64, dx: i64| copy_cost((luma, stride), (x, y, w, h), valid, (dy, dx));
        let mut best: Option<([i32; 2], u64, u128)> = None;
        if w < SIDE || h < SIDE {
            if !small {
                return None;
            }
            let prev4 = self.ensure_prev4(luma, stride);
            if w >= SMALL_SIDE && h >= SMALL_SIDE {
                for oy in (0..=h - SMALL_SIDE).step_by(SMALL_SIDE) {
                    for ox in (0..=w - SMALL_SIDE).step_by(SMALL_SIDE) {
                        let (ax, ay) = (x + ox, y + oy);
                        if ax < self.columns4
                            && ay < self.rows4
                            && !self.is_uniform((luma, stride), (ax, ay), true)
                            && Self::scan_chain_rd(
                                prev4,
                                self.columns4,
                                (ax, ay),
                                (MAX_SCAN, MAX_CANDIDATES, min_score),
                                &cost,
                                &score,
                                &mut best,
                            )
                        {
                            return best.map(|(mv, sse, _)| (mv, sse));
                        }
                    }
                }
            }
            let (ax, ay) = (x & !(SIDE - 1), y & !(SIDE - 1));
            if ax < self.columns
                && ay < self.rows
                && Self::scan_chain_rd(
                    &self.prev,
                    self.columns,
                    (ax, ay),
                    (MAX_SCAN, MAX_CANDIDATES, min_score),
                    &cost,
                    &score,
                    &mut best,
                )
            {
                return best.map(|(mv, sse, _)| (mv, sse));
            }
            if let Some(shift) = coarse_shift
                && best.is_none_or(|(_, sse, _)| sse > (w * h) as u64)
                && w >= SMALL_SIDE
                && h >= SMALL_SIDE
            {
                let prev4_q = self.ensure_prev4_coarse(luma, stride, shift);
                for oy in (0..=h - SMALL_SIDE).step_by(SMALL_SIDE) {
                    for ox in (0..=w - SMALL_SIDE).step_by(SMALL_SIDE) {
                        let (ax, ay) = (x + ox, y + oy);
                        if ax < self.columns4
                            && ay < self.rows4
                            && !self.is_uniform((luma, stride), (ax, ay), true)
                            && Self::scan_chain_rd(
                                prev4_q,
                                self.columns4,
                                (ax, ay),
                                (MAX_SCAN_COARSE, MAX_CANDIDATES_COARSE, min_score),
                                &cost,
                                &score,
                                &mut best,
                            )
                        {
                            return best.map(|(mv, sse, _)| (mv, sse));
                        }
                    }
                }
                if best.is_none() {
                    let prev4_g = self.ensure_prev4_grad(luma, stride, shift);
                    for oy in (0..=h - SMALL_SIDE).step_by(SMALL_SIDE) {
                        for ox in (0..=w - SMALL_SIDE).step_by(SMALL_SIDE) {
                            let (ax, ay) = (x + ox, y + oy);
                            if ax < self.columns4
                                && ay < self.rows4
                                && !self.is_uniform((luma, stride), (ax, ay), true)
                                && Self::scan_chain_rd(
                                    prev4_g,
                                    self.columns4,
                                    (ax, ay),
                                    (MAX_SCAN_COARSE, MAX_CANDIDATES_COARSE, min_score),
                                    &cost,
                                    &score,
                                    &mut best,
                                )
                            {
                                return best.map(|(mv, sse, _)| (mv, sse));
                            }
                        }
                    }
                }
            }
            return Some(refine_rd(
                best.map(|(mv, sse, _)| (mv, sse))?,
                min_score,
                cost,
                score,
            ));
        }

        if x >= self.columns || y >= self.rows {
            return None;
        }
        let mut searched_top_left = false;
        if !self.is_uniform((luma, stride), (x, y), false) {
            searched_top_left = true;
            if Self::scan_chain_rd(
                &self.prev,
                self.columns,
                (x, y),
                (MAX_SCAN, MAX_CANDIDATES, min_score),
                &cost,
                &score,
                &mut best,
            ) {
                return best.map(|(mv, sse, _)| (mv, sse));
            }
        }
        if w > SIDE || h > SIDE || !searched_top_left {
            let candidates = [
                (SIDE, 0),
                (SIDE * 2, 0),
                (0, SIDE),
                (w - SIDE, h - SIDE),
                (
                    ((w - SIDE) / 2) & !(SIDE - 1),
                    ((h - SIDE) / 2) & !(SIDE - 1),
                ),
                (w - SIDE, 0),
                (0, h - SIDE),
            ];
            let mut seen_probes = [(usize::MAX, usize::MAX); 8];
            let mut nseen = 0usize;
            if searched_top_left {
                seen_probes[0] = (0, 0);
                nseen = 1;
            }
            for &(ox, oy) in &candidates {
                if ox + SIDE > w || oy + SIDE > h || seen_probes[..nseen].contains(&(ox, oy)) {
                    continue;
                }
                seen_probes[nseen] = (ox, oy);
                nseen += 1;
                let (ax, ay) = (x + ox, y + oy);
                if ax >= self.columns
                    || ay >= self.rows
                    || self.is_uniform((luma, stride), (ax, ay), false)
                {
                    continue;
                }
                if Self::scan_chain_rd(
                    &self.prev,
                    self.columns,
                    (ax, ay),
                    (SUB_MAX_SCAN, SUB_MAX_CANDIDATES, min_score),
                    &cost,
                    &score,
                    &mut best,
                ) {
                    return best.map(|(mv, sse, _)| (mv, sse));
                }
            }
            if !searched_top_left
                && best.is_none()
                && Self::scan_chain_rd(
                    &self.prev,
                    self.columns,
                    (x, y),
                    (MAX_SCAN, MAX_CANDIDATES, min_score),
                    &cost,
                    &score,
                    &mut best,
                )
            {
                return best.map(|(mv, sse, _)| (mv, sse));
            }
        }
        if let Some(shift) = coarse_shift
            && best.is_none_or(|(_, sse, _)| sse > (w * h) as u64)
            && !self.is_uniform((luma, stride), (x, y), false)
        {
            let prev8_q = self.ensure_prev8_coarse(luma, stride, shift);
            if Self::scan_chain_rd(
                prev8_q,
                self.columns,
                (x, y),
                (MAX_SCAN_COARSE, MAX_CANDIDATES_COARSE, min_score),
                &cost,
                &score,
                &mut best,
            ) {
                return best.map(|(mv, sse, _)| (mv, sse));
            }
            if best.is_none() {
                let prev8_g = self.ensure_prev8_grad(luma, stride, shift);
                if Self::scan_chain_rd(
                    prev8_g,
                    self.columns,
                    (x, y),
                    (MAX_SCAN_COARSE, MAX_CANDIDATES_COARSE, min_score),
                    &cost,
                    &score,
                    &mut best,
                ) {
                    return best.map(|(mv, sse, _)| (mv, sse));
                }
            }
        }
        Some(refine_rd(
            best.map(|(mv, sse, _)| (mv, sse))?,
            min_score,
            cost,
            score,
        ))
    }
}

/// Full-avalanche 32-bit mix so low-zero hashes spread across all buckets.
#[inline]
fn mix_hash(mut x: u32) -> usize {
    x ^= x >> 16;
    x = x.wrapping_mul(0x7FEB_352D);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846C_A68B);
    x ^= x >> 16;
    x as usize
}

/// Inserts `(hash, at)` into the open-addressed `heads` table, returning the
/// previous position for `hash` when it was already present.
#[inline]
fn insert_head(heads: &mut [(u32, u32)], hash: u32, at: u32) -> Option<u32> {
    let mask = heads.len() - 1;
    let mut slot = mix_hash(hash) & mask;
    loop {
        let (key, last) = heads[slot];
        if last == u32::MAX {
            heads[slot] = (hash, at);
            return None;
        }
        if key == hash {
            heads[slot].1 = at;
            return Some(last);
        }
        slot = (slot + 1) & mask;
    }
}

/// The vector and squared error of the copy `(dy, dx)` samples away of the
/// `w x h` luma block at `(x, y)`, `None` when `valid` refuses it or it
/// leaves `luma`.
fn copy_cost(
    (luma, stride): (&[u16], usize),
    (x, y, w, h): (usize, usize, usize, usize),
    valid: &impl Fn([i32; 2]) -> bool,
    (dy, dx): (i64, i64),
) -> Option<([i32; 2], u64)> {
    let dims = BlockDims::new(w, h).ok()?;
    let block = luma.get(y * stride + x..)?;
    let (sy, sx) = (y as i64 + dy, x as i64 + dx);
    let mv = [i32::try_from(dy * 8).ok()?, i32::try_from(dx * 8).ok()?];
    if sy < 0 || sx < 0 || !valid(mv) {
        return None;
    }
    let source = luma.get(sy as usize * stride + sx as usize..)?;
    if source.len() < (h - 1) * stride + w {
        return None;
    }
    Some((mv, kernels().sse(block, stride, source, stride, dims)))
}

/// `best` or the lowest-score vector within [`REFINE`] samples of it.
fn refine_rd(
    mut best: ([i32; 2], u64),
    min_score: u128,
    cost: impl Fn(i64, i64) -> Option<([i32; 2], u64)>,
    score: impl Fn([i32; 2], u64) -> u128,
) -> ([i32; 2], u64) {
    let mut best_score = score(best.0, best.1);
    if best_score <= min_score {
        return best;
    }
    let (row, col) = (i64::from(best.0[0] / 8), i64::from(best.0[1] / 8));
    for dy in -REFINE..=REFINE {
        for dx in -REFINE..=REFINE {
            if (dy, dx) == (0, 0) {
                continue;
            }
            if let Some(found) = cost(row + dy, col + dx) {
                let s = score(found.0, found.1);
                if s < best_score {
                    best_score = s;
                    best = found;
                }
            }
        }
    }
    best
}

/// The squared error of the § 7.13.3.18 `BILINEAR` prediction of the `w x h`
/// luma block at `(x, y)` of `luma` (stride and padded width `stride`,
/// `height` rows) at `mv` (in 1/8 samples), using `predicted` as scratch.
fn subpel_sse(
    (luma, stride, height, bit_depth): (&[u16], usize, usize, BitDepth),
    (x, y, w, h): (usize, usize, usize, usize),
    mv: [i32; 2],
    predicted: &mut Vec<u16>,
) -> Option<u64> {
    let (Ok(view), Ok(dims), Some(block)) = (
        PlaneSlice::from_strided(luma, stride, stride, height),
        BlockDims::new(w, h),
        luma.get(y * stride + x..),
    ) else {
        return None;
    };
    predicted.resize(w * h, 0);
    let params = SubpelPredictParams {
        interp: InterpolationFilter::Bilinear,
        w,
        h,
        start_x: (i32::try_from(x).ok()? * 8 + mv[1]) << 7,
        start_y: (i32::try_from(y).ok()? * 8 + mv[0]) << 7,
        step_x: 1 << 10,
        step_y: 1 << 10,
        first_x: 0,
        first_y: 0,
        last_x: i32::try_from(stride).ok()? - 1,
        last_y: i32::try_from(height).ok()? - 1,
        bit_depth,
    };
    subpel_predict_block_into_with(crate::simd_backend()?, &view, &params, predicted).ok()?;
    Some(kernels().sse(block, stride, predicted, w, dims))
}

/// `best` or the vector with the lowest squared error of a half-sample and
/// then a quarter-sample step to the 8 neighbours of the best that `valid`
/// accepts. The error is that of the `w x h` luma block at `(x, y)` of
/// `luma` (stride and padded width `stride`, `height` rows) against the
/// § 7.13.3.18 `BILINEAR` prediction from `luma` at the vector, the filter
/// that § 5.20.5.4 gives every IntraBC leaf.
fn refine_quarter(
    plane: (&[u16], usize, usize, BitDepth),
    rect: (usize, usize, usize, usize),
    valid: impl Fn([i32; 2]) -> bool,
    mut best: ([i32; 2], u64),
    predicted: &mut Vec<u16>,
) -> ([i32; 2], u64) {
    for step in SUBPEL_STEPS {
        let center = best.0;
        for [dy, dx] in NEIGHBOURS {
            let mv = [center[0] + dy * step, center[1] + dx * step];
            if valid(mv)
                && let Some(sse) = subpel_sse(plane, rect, mv, predicted)
                && sse < best.1
            {
                best = (mv, sse);
            }
        }
    }
    best
}

/// The coded rate of `IntrabcModes { bv, drl, morph: false }` at `leaf`,
/// counting `intrabc_mode`, the truncated-unary BVP DRL index bits,
/// `intrabc_precision`, the joint-shell BVD and `morph_pred`; `None` when
/// the vector difference cannot be coded with this reference.
#[cold]
#[inline(never)]
pub(crate) fn intrabc_bv_rate(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    bv: MotionVector,
    drl: usize,
    refs: &IntrabcRefMvs,
) -> Result<Option<Bits>> {
    let mut sink = RateSink::frozen();
    match syntax.write_intrabc_with_refs(
        leaf,
        IntrabcModes {
            bv,
            drl,
            morph: false,
        },
        refs,
        &mut sink,
    ) {
        Ok(()) => Ok(Some(sink.bits)),
        Err(EncoderSyntaxError::Unsupported(_)) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Prices shortlisted DRL entries in trial order. Ties keep the first trial.
pub(crate) fn best_drl_for_refs(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    bv: MotionVector,
    refs: &IntrabcRefMvs,
) -> Result<Option<(usize, Bits)>> {
    if refs.is_empty() {
        return Ok(None);
    }
    let mut best = None;
    let mut consider = |drl, best: &mut Option<(usize, Bits)>| -> Result<()> {
        if let Some(bits) = intrabc_bv_rate(syntax, leaf, bv, drl, refs)?
            && best.is_none_or(|(_, cost)| bits < cost)
        {
            *best = Some((drl, bits));
        }
        Ok(())
    };
    if let Some(exact) = refs.iter().position(|&r| r == bv) {
        consider(exact, &mut best)?;
        if exact > 0 {
            consider(0, &mut best)?;
        }
        if best.is_some() {
            return Ok(best);
        }
    }
    let mut order = [(0, 0); IntrabcRefMvs::CAPACITY];
    let order = &mut order[..refs.len()];
    for (i, r) in refs.iter().enumerate() {
        order[i] = (approx_bvd_bits(bv, *r) + (i as u32) * 2, i);
    }
    order.sort_unstable();
    let (near, rest) = order.split_at(order.len().min(2));
    for &(_, drl) in near {
        consider(drl, &mut best)?;
    }
    if near.iter().all(|&(_, drl)| drl != 0) {
        consider(0, &mut best)?;
    }
    if best.is_none() {
        for &(_, drl) in rest {
            if drl != 0 {
                consider(drl, &mut best)?;
            }
        }
    }
    Ok(best)
}

/// Appends the IntraBC candidate `(bv, drl)` (and its `morph_pred = 1` twin
/// when `morph` is enabled and valid) to `out`.
fn push_intrabc_candidate(
    syntax: &IntraTileSyntax,
    vectors: &IntrabcVectors,
    (bv, drl): (MotionVector, usize),
    morph: bool,
    out: &mut Vec<LeafChoice>,
) {
    if morph && syntax.intrabc_morph_coded() && vectors.morph_valid(bv) {
        #[cfg(test)]
        if FORCE_MORPH.get() {
            out.push(LeafChoice::intrabc(IntrabcModes {
                bv,
                drl,
                morph: true,
            }));
            return;
        }
        out.push(LeafChoice::intrabc(IntrabcModes {
            bv,
            drl,
            morph: false,
        }));
        out.push(LeafChoice::intrabc(IntrabcModes {
            bv,
            drl,
            morph: true,
        }));
    } else {
        out.push(LeafChoice::intrabc(IntrabcModes {
            bv,
            drl,
            morph: false,
        }));
    }
}

/// Approximate bits of the difference of `bv` and `reference`, fitted to
/// [`intrabc_bv_rate`] at the default CDFs. The split of the shell
/// |row| + |col| costs about as many bits as its class, but few when the
/// smaller part is at most one unit of the coded precision.
pub(crate) fn approx_bvd_bits(bv: MotionVector, reference: MotionVector) -> u32 {
    let (precision, mvd) = coded_difference(bv, reference);
    let shift = MV_PRECISION_EIGHTH_PEL - precision;
    let [row, col] = [mvd.row, mvd.col].map(|part| part.unsigned_abs() >> shift);
    let class = (row + col).max(1).ilog2();
    match row.min(col) {
        _ if bv == reference => 0,
        low @ 0..=1 => class + 5 + low,
        _ => 2 * class + 4,
    }
}

/// Estimates DRL and BVD costs during vector search, before exact pricing.
fn approx_bv_rd(mv: [i32; 2], sse: u64, refs: &[MotionVector], lambda: Lambda) -> u128 {
    let min_bvd = refs
        .iter()
        .enumerate()
        .map(|(i, &r)| {
            let [row, col] = mv;
            approx_bvd_bits(MotionVector { row, col }, r) + (i as u32) * 2
        })
        .min()
        .unwrap_or(8);
    let res_bits = if sse < 4 {
        0
    } else {
        (sse.ilog2() * 2).min(48)
    };
    RdCost {
        distortion: sse,
        rate: Bits::whole(min_bvd + 4 + res_bits),
    }
    .cost(lambda)
}

fn step_search_drl(
    (luma, stride): (&[u16], usize),
    rect: (usize, usize, usize, usize),
    valid: &impl Fn([i32; 2]) -> bool,
    refs: &[MotionVector],
    lambda: Lambda,
    seed_mv: Option<[i32; 2]>,
) -> Option<([i32; 2], u64)> {
    let (w, h) = (rect.2 as i64, rect.3 as i64);
    let is_small = rect.2 < SIDE || rect.3 < SIDE;
    let seeds: &[(i64, i64)] = if is_small {
        &[
            (0i64, -w),
            (-h, 0),
            (0, -w * 2),
            (-h * 2, 0),
            (0, -16),
            (-16, 0),
            (0, -32),
            (-32, 0),
            (0, -64),
            (-64, 0),
            (0, -128),
            (-128, 0),
        ]
    } else {
        &[
            (0i64, -w),
            (-h, 0),
            (0, -w * 2),
            (-h * 2, 0),
            (0, -64),
            (-64, 0),
            (0, -128),
            (-128, 0),
            (0, -192),
            (-192, 0),
            (0, -256),
            (-256, 0),
            (0, -320),
            (-320, 0),
            (0, -384),
            (-384, 0),
            (0, -448),
            (0, -512),
            (-128, -128),
        ]
    };
    let mut best: Option<(u128, [i32; 2], u64)> = None;
    let mut eval = |(dy, dx): (i64, i64)| {
        if let Some((mv, sse)) = copy_cost((luma, stride), rect, valid, (dy, dx)) {
            let j = approx_bv_rd(mv, sse, refs, lambda);
            if best.is_none_or(|(bj, ..)| j < bj) {
                best = Some((j, mv, sse));
            }
        }
    };
    if let Some(mv) = seed_mv {
        eval((i64::from(mv[0] / 8), i64::from(mv[1] / 8)));
    }
    for &r in refs {
        eval((
            i64::from(r.row.div_euclid(8)),
            i64::from(r.col.div_euclid(8)),
        ));
    }
    for &s in seeds {
        eval(s);
    }
    let (mut best_j, mut best_mv, mut best_sse) = best?;
    if best_sse == 0 {
        return Some((best_mv, best_sse));
    }
    let dirs = [(-1i64, 0i64), (1, 0), (0, -1), (0, 1)];
    let steps: &[i64] = if is_small {
        &[8, 4, 2, 1]
    } else {
        &[32, 16, 8, 4, 2, 1]
    };
    for &step in steps {
        let (cy, cx) = (i64::from(best_mv[0] / 8), i64::from(best_mv[1] / 8));
        for &(dr, dc) in &dirs {
            let (ny, nx) = (cy + dr * step, cx + dc * step);
            if let Some((mv, sse)) = copy_cost((luma, stride), rect, valid, (ny, nx)) {
                let j = approx_bv_rd(mv, sse, refs, lambda);
                if j < best_j {
                    best_j = j;
                    best_mv = mv;
                    best_sse = sse;
                }
            }
        }
        if best_sse == 0 {
            break;
        }
    }
    Some((best_mv, best_sse))
}

/// Price the hash and step-search vectors with [`best_drl_for_refs`]. Also
/// try every admissible reference as a zero-BVD candidate.
#[inline(never)]
fn intrabc_choices_drl(
    syntax: &mut IntraTileSyntax,
    coder: &SourceResidualCoder<'_>,
    leaf: &LeafBlock,
    vectors: &IntrabcVectors,
    (small, subpel, morph): (bool, bool, bool),
    lambda: Lambda,
    (predicted, out): (&mut Vec<u16>, &mut Vec<LeafChoice>),
) -> Result<()> {
    let Some(search) = coder.intrabc else {
        return Ok(());
    };
    let (w, h) = leaf.dimensions()?;
    if !small && (w < SIDE || h < SIDE) {
        return Ok(());
    }
    let (luma, stride, _, height) = coder.source.luma();
    let plane = (luma, stride, height, coder.bit_depth);
    let valid = |[row, col]: [i32; 2]| vectors.valid(MotionVector { row, col });
    let rect = (leaf.col4() * 4, leaf.row4() * 4, w, h);
    let refs = syntax.intrabc_stack(leaf)?;
    let mut hash_cand: Option<(MotionVector, usize)> = None;
    let mut hash_exact = false;
    let mut hash_seed = None;
    let shift = u32::from(coder.bit_depth.bits()).saturating_sub(4);
    if let Some(mut best) =
        search.search_rd_depth((luma, stride), rect, valid, small, &refs, (lambda, shift))
    {
        hash_exact = best.1 == 0;
        hash_seed = Some(best.0);
        if subpel && best.1 != 0 {
            best = refine_quarter(plane, rect, valid, best, predicted);
        }
        let ([row, col], _) = best;
        #[cfg(test)]
        let [row, col] = quarter_moved([row, col], valid);
        let bv = MotionVector { row, col };
        if let Some((drl, _)) = best_drl_for_refs(syntax, leaf, bv, &refs)? {
            hash_cand = Some((bv, drl));
        }
    }
    let mut best_ref: Option<(u128, MotionVector, usize)> = None;
    for (idx, &bv) in refs.iter().enumerate() {
        if !vectors.valid(bv)
            || refs[..idx].contains(&bv)
            || hash_cand.is_some_and(|(hash_bv, _)| hash_bv == bv)
        {
            continue;
        }
        let sse = if (bv.row | bv.col).trailing_zeros() >= 3 {
            copy_cost(
                (luma, stride),
                rect,
                &valid,
                (i64::from(bv.row / 8), i64::from(bv.col / 8)),
            )
            .map(|(_, sse)| sse)
        } else {
            subpel_sse(plane, rect, [bv.row, bv.col], predicted)
        };
        let Some(sse) = sse else {
            continue;
        };
        let Some(rate) = intrabc_bv_rate(syntax, leaf, bv, idx, &refs)? else {
            continue;
        };
        let j = RdCost {
            distortion: sse,
            rate,
        }
        .cost(lambda);
        if best_ref.is_none_or(|(best_j, ..)| j < best_j) {
            best_ref = Some((j, bv, idx));
        }
    }
    let mut step_cand: Option<(MotionVector, usize)> = None;
    let area_sse_ok = best_ref.is_some_and(|(j, ..)| j == 0);
    if !hash_exact
        && !area_sse_ok
        && (small || (w >= SIDE && h >= SIDE))
        && search.any_non_uniform((luma, stride), rect)
        && let Some(mut best) =
            step_search_drl((luma, stride), rect, &valid, &refs, lambda, hash_seed)
    {
        if subpel && best.1 != 0 {
            best = refine_quarter(plane, rect, valid, best, predicted);
        }
        let bv = MotionVector {
            row: best.0[0],
            col: best.0[1],
        };
        if hash_cand.is_none_or(|(hbv, _)| hbv != bv)
            && best_ref.is_none_or(|(_, rbv, _)| rbv != bv)
            && let Some((drl, _)) = best_drl_for_refs(syntax, leaf, bv, &refs)?
        {
            step_cand = Some((bv, drl));
        }
    }
    if let Some(cand) = hash_cand {
        push_intrabc_candidate(syntax, vectors, cand, morph, out);
    }
    if let Some(cand) = step_cand {
        push_intrabc_candidate(syntax, vectors, cand, morph, out);
    }
    if let Some((_, bv, drl)) = best_ref {
        push_intrabc_candidate(syntax, vectors, (bv, drl), morph, out);
    }
    Ok(())
}

/// Appends the IntraBC candidates of `leaf` in a frame whose block hashes
/// `coder` holds into `out`: the [`BvSearch::search`] copy of its luma source
/// among the vectors the leaf may code (a leaf under 8 samples on a side only
/// with `small`), refined to quarter samples with `subpel` ([`refine_quarter`]),
/// with the `RefMvIdx` whose reference vector it equals or is closest to
/// (when `drl_bits == 0`) or minimizes the coded DRL plus BVD rate (when
/// `drl_bits > 0`, also seeding valid reference vectors as zero-BVD
/// candidates), and with `morph` where the frame codes `morph_pred` also its
/// twin with `morph_pred = 1`; none without a copy.
pub(crate) fn intrabc_choices(
    syntax: &mut IntraTileSyntax,
    coder: &SourceResidualCoder<'_>,
    leaf: &LeafBlock,
    (small, subpel, morph, drl_bits): (bool, bool, bool, u8),
    lambda: Lambda,
    predicted: &mut Vec<u16>,
    out: &mut Vec<LeafChoice>,
) -> Result<()> {
    let Some(search) = coder.intrabc else {
        return Ok(());
    };
    let Some(vectors) = syntax.intrabc_vectors(leaf) else {
        return Ok(());
    };
    if drl_bits > 0 {
        return intrabc_choices_drl(
            syntax,
            coder,
            leaf,
            &vectors,
            (small, subpel, morph),
            lambda,
            (predicted, out),
        );
    }
    let (w, h) = leaf.dimensions()?;
    let (luma, stride, _, height) = coder.source.luma();
    let valid = |[row, col]: [i32; 2]| vectors.valid(MotionVector { row, col });
    let rect = (leaf.col4() * 4, leaf.row4() * 4, w, h);
    let Some(mut best) = search.search((luma, stride), rect, valid, small) else {
        return Ok(());
    };
    if subpel && best.1 != 0 {
        let plane = (luma, stride, height, coder.bit_depth);
        best = refine_quarter(plane, rect, valid, best, predicted);
    }
    let ([row, col], _) = best;
    #[cfg(test)]
    let [row, col] = quarter_moved([row, col], valid);
    let bv = MotionVector { row, col };
    let refs = syntax.intrabc_stack(leaf)?;
    let distance =
        |r: &MotionVector| (bv.row - r.row).unsigned_abs() + (bv.col - r.col).unsigned_abs();
    let drl = (0..refs.len())
        .min_by_key(|&i| distance(&refs[i]))
        .unwrap_or(0);
    push_intrabc_candidate(syntax, &vectors, (bv, drl), morph, out);
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// Keeps only the `morph_pred = 1` twin of each IntraBC candidate on
    /// this thread.
    pub(crate) static FORCE_MORPH: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
    /// Moves each IntraBC vector on this thread by a quarter sample where a
    /// moved vector is valid.
    pub(crate) static QUARTER_BV: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// `bv` moved by the first quarter-sample step (in 1/8 samples) that
/// `valid` accepts, with [`QUARTER_BV`]; else `bv`.
#[cfg(test)]
fn quarter_moved(bv: [i32; 2], valid: impl Fn([i32; 2]) -> bool) -> [i32; 2] {
    const STEPS: [[i32; 2]; 6] = [[2, 2], [0, 2], [2, 0], [-2, -2], [0, -2], [-2, 0]];
    if !QUARTER_BV.get() {
        return bv;
    }
    STEPS
        .iter()
        .map(|step| [bv[0] + step[0], bv[1] + step[1]])
        .find(|&moved| valid(moved))
        .unwrap_or(bv)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 64x32 plane of noise with the 16x8 block at (8, 4) copied to
    /// (40, 20) and a near copy (one sample changed) at (24, 12).
    fn plane() -> Vec<u16> {
        let mut plane: Vec<u16> = (0..64 * 32u32)
            .map(|i| ((i.wrapping_mul(2_654_435_761) >> 7) % 1021) as u16)
            .collect();
        for row in 0..8 {
            for col in 0..16 {
                let sample = plane[(4 + row) * 64 + 8 + col];
                plane[(20 + row) * 64 + 40 + col] = sample;
                plane[(12 + row) * 64 + 24 + col] = sample;
            }
        }
        plane[(12 + 7) * 64 + 24 + 15] ^= 1;
        plane
    }

    #[test]
    fn finds_a_copy_after_nine_strided_rows() {
        let plane: Vec<u16> = (0..17 * 11).map(|i| (i % 99) as u16).collect();
        let search = BvSearch::new(&plane, 11, (8, 17), 64);
        let found = search.search((&plane, 11), (0, 9, 8, 8), |_| true, false);
        assert_eq!(found, Some(([-9 * 8, 0], 0)));
    }

    #[test]
    fn finds_the_exact_earlier_copy() {
        let plane = plane();
        let search = BvSearch::new(&plane, 64, (64, 32), 64);
        let found = search.search((&plane, 64), (40, 20, 16, 8), |_| true, false);
        assert_eq!(found, Some(([-16 * 8, -32 * 8], 0)));
    }

    #[test]
    fn keeps_the_first_of_two_exact_copies() {
        let mut plane = plane();
        plane[(12 + 7) * 64 + 24 + 15] = plane[(4 + 7) * 64 + 8 + 15];
        let search = BvSearch::new(&plane, 64, (64, 32), 64);
        let found = search.search((&plane, 64), (40, 20, 16, 8), |_| true, false);
        assert_eq!(found, Some(([-8 * 8, -16 * 8], 0)));
    }

    /// Without the exact copy, the hash of the top-left 8x8 still finds the
    /// near copy, whose squared error is the one changed sample.
    #[test]
    fn falls_back_to_valid_near_copies() {
        let plane = plane();
        let search = BvSearch::new(&plane, 64, (64, 32), 64);
        let found = search.search((&plane, 64), (40, 20, 16, 8), |mv| mv[0] != -16 * 8, false);
        assert_eq!(found, Some(([-8 * 8, -16 * 8], 1)));
        assert_eq!(
            search.search((&plane, 64), (40, 20, 16, 8), |_| false, false),
            None
        );
        assert_eq!(
            search.search((&plane, 64), (40, 20, 4, 8), |_| true, false),
            None
        );
    }

    #[test]
    fn handles_uniform_and_low_zero_bit_planes() {
        let flat = vec![128u16; 64 * 32];
        let search = BvSearch::new(&flat, 64, (64, 32), 64);
        assert_eq!(
            search.search((&flat, 64), (16, 8, 8, 8), |mv| mv == [-8 * 8, 0], false),
            Some(([-8 * 8, 0], 0))
        );

        let mut state = 0xD1B5_4A32_D192_ED03u64;
        let mut binary: Vec<u16> = (0..64 * 32)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                if state & 1 == 0 { 0 } else { 128 }
            })
            .collect();
        for row in 0..8 {
            for col in 0..8 {
                binary[(16 + row) * 64 + 32 + col] = binary[(4 + row) * 64 + 8 + col];
            }
        }
        let search = BvSearch::new(&binary, 64, (64, 32), 64);
        assert_eq!(
            search.search((&binary, 64), (32, 16, 8, 8), |_| true, false),
            Some(([-12 * 8, -24 * 8], 0))
        );
    }

    #[test]
    fn finds_16x16_with_uniform_top_left_and_4x8_small_copy() {
        let mut img = vec![234u16; 64 * 48];
        for r in 0..8 {
            for c in 0..8 {
                let v = if (r + c * 3) % 5 < 2 { 40 } else { 200 };
                img[(12 + r) * 64 + 16 + c] = v;
                img[(32 + r) * 64 + 48 + c] = v;
            }
        }
        for r in 0..8 {
            for c in 0..4 {
                let v = if (r * 3 + c) % 4 == 0 { 30 } else { 190 };
                img[(4 + r) * 64 + 28 + c] = v;
                img[(32 + r) * 64 + 28 + c] = v;
            }
        }
        img[32 * 64 + 24] = 99;
        let search = BvSearch::new(&img, 64, (64, 48), 64);
        assert_eq!(
            search.search((&img, 64), (40, 24, 16, 16), |_| true, false),
            Some(([-20 * 8, -32 * 8], 0))
        );
        assert_eq!(
            search.search((&img, 64), (28, 32, 4, 8), |_| true, true),
            Some(([-28 * 8, 0], 0))
        );
    }

    #[test]
    fn finds_bottom_right_match_on_large_block() {
        let mut img = vec![200u16; 96 * 96];
        for r in 0..8 {
            for c in 0..8 {
                let v = if (r + c * 2) % 3 == 0 { 30 } else { 220 };
                img[(40 + r) * 96 + 40 + c] = v;
                img[(64 + 24 + r) * 96 + 64 + 24 + c] = v;
            }
        }
        img[64 * 96 + 64] = 120;
        let search = BvSearch::new(&img, 96, (96, 96), 64);
        assert_eq!(
            search.search((&img, 96), (64, 64, 32, 32), |_| true, false),
            Some(([-48 * 8, -48 * 8], 120_u16.abs_diff(200).pow(2) as u64))
        );
    }

    /// A copy lower than the block in the superblock to the left is found, and
    /// a vector along one axis beats a shorter diagonal one.
    #[test]
    fn search_rd_follows_decode_order_and_the_split_of_the_vector() {
        let refs = [MotionVector::default()];
        let lambda = Lambda::from_qindex(160, BitDepth::Eight).unwrap();
        for (sources, expected) in [
            (&[(16, 40)][..], [40, -80]),
            (&[(54, 5), (11, 0)][..], [0, -85]),
        ] {
            let mut img: Vec<u16> = (0..128 * 64u32)
                .map(|i| ((i.wrapping_mul(2_654_435_761) >> 7) % 251) as u16)
                .collect();
            for &(sx, sy) in sources {
                for (r, c) in (0..8).flat_map(|r| (0..8).map(move |c| (r, c))) {
                    img[(sy + r) * 128 + sx + c] = img[r * 128 + 96 + c];
                }
            }
            let search = BvSearch::new(&img, 128, (128, 64), 64);
            assert_eq!(
                search.search_rd((&img, 128), (96, 0, 8, 8), |_| true, false, &refs, lambda),
                Some((expected.map(|d| d * 8), 0))
            );
        }
    }

    /// Prefers a closer IntraBC reference over a tiny SSE difference.
    #[test]
    fn search_rd_prefers_closer_ref_over_tiny_sse_difference() {
        let mut img = vec![0u16; 96 * 32];
        for r in 0..8 {
            for c in 0..16 {
                let v = ((r * 13 + c * 29) % 200 + 20) as u16;
                img[r * 96 + c] = v;
                img[r * 96 + 32 + c] = v;
                img[r * 96 + 64 + c] = v;
            }
        }
        img[32 + 8] ^= 1;
        let search = BvSearch::new(&img, 96, (96, 32), 64);
        let refs = [MotionVector {
            row: 0,
            col: -32 * 8,
        }];
        let lambda = Lambda::from_qindex(160, BitDepth::Eight).unwrap();
        let found = search.search_rd((&img, 96), (64, 0, 16, 8), |_| true, false, &refs, lambda);
        assert_eq!(found, Some(([0, -32 * 8], 1)));
    }

    /// Prefers a lower-rate zero-SSE copy over an earlier zero-SSE copy.
    #[test]
    fn search_rd_prefers_lower_rate_among_multiple_zero_sse_copies() {
        let mut img = vec![0u16; 96 * 32];
        for r in 0..8 {
            for c in 0..16 {
                let v = ((r * 13 + c * 29) % 200 + 20) as u16;
                img[r * 96 + c] = v;
                img[r * 96 + 32 + c] = v;
                img[r * 96 + 64 + c] = v;
            }
        }
        let search = BvSearch::new(&img, 96, (96, 32), 64);
        let refs = [MotionVector {
            row: 0,
            col: -64 * 8,
        }];
        let lambda = Lambda::from_qindex(160, BitDepth::Eight).unwrap();
        let found = search.search_rd((&img, 96), (64, 0, 16, 8), |_| true, false, &refs, lambda);
        assert_eq!(found, Some(([0, -64 * 8], 0)));
    }

    #[test]
    fn search_rd_grad_fallback_finds_dc_shifted_copy() {
        let mut img = vec![24u16; 96 * 32];
        for r in 0..16 {
            for c in 0..16 {
                let pat = if (r + c) % 3 == 0 {
                    40
                } else if r < 8 {
                    110
                } else {
                    180
                };
                img[r * 96 + c] = pat;
                img[r * 96 + 48 + c] = pat + 10;
            }
        }
        let search = BvSearch::new(&img, 96, (96, 32), 64);
        let lambda = Lambda::from_qindex(140, BitDepth::Eight).unwrap();
        let found = search.search_rd_depth(
            (&img, 96),
            (48, 0, 16, 16),
            |mv| mv[1] <= -16 * 8,
            false,
            &[],
            (lambda, 4),
        );
        assert_eq!(found, Some(([0, -48 * 8], 256 * 10 * 10)));
    }
}
