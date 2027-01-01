// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Intra block copy search: a table of the 8x8 block hashes of the luma
//! source finds earlier copies of a leaf, and a +-4 sample search refines
//! the closest one.

pub(crate) mod morph;

use std::sync::OnceLock;

use crate::encoder_syntax::{
    EncoderSyntaxError, IntraTileSyntax, IntrabcModes, IntrabcVectors, LeafBlock,
    MV_PRECISION_EIGHTH_PEL, MotionVector, coded_difference,
};

use crate::frame::by_depth;
use crate::intra_frame::SourceResidualCoder;
use crate::kernels::hash::{UNIFORM_8X8, hash_col_4, hash_col_8, hash_row_4, hash_row_8};
use crate::kernels::{BlockDims, kernels};
use crate::mode_decision::leaf_rect;
use crate::padded_source::Source;
use crate::rd::coeff_rate::RateSink;
use crate::rd::{Bits, Lambda, RdCost};
use crate::screen::FrameScreenClass;
use crate::tile_writer::{LeafChoice, Result};
use splot_core::simd::SimdBackend;
use splot_decode::codec_shared::filters::wienerns_lr::intrabc_ref_mv_stack::IntrabcRefMvs;
use splot_recon::{BitDepth, ReconSample};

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
    backend: Option<SimdBackend>,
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
    #[cfg(test)]
    pub(crate) fn of_source(source: &Source, sb: usize) -> Self {
        Self::with_backend(crate::test_simd_backend(), source, sb)
    }

    /// The block hashes of the padded luma of `source`.
    pub(crate) fn with_backend(backend: SimdBackend, source: &Source, sb: usize) -> Self {
        by_depth!(source, source => {
            let (luma, stride, width, height) = source.luma();
            Self::build(Some(backend), luma, stride, (width, height), sb)
        })
    }

    #[cfg(test)]
    fn new<T: ReconSample>(luma: &[T], stride: usize, size: (usize, usize), sb: usize) -> Self {
        Self::build(crate::simd_backend(), luma, stride, size, sb)
    }

    /// The hashes of every 8x8 block of the `width x height` plane
    /// `luma` with stride `stride`, coded in superblocks of `sb` samples; 4x4
    /// hashes are built lazily on demand.
    fn build<T: ReconSample>(
        backend: Option<SimdBackend>,
        luma: &[T],
        stride: usize,
        (width, height): (usize, usize),
        sb: usize,
    ) -> Self {
        let columns = (width + 1).saturating_sub(SIDE);
        let rows = (height + 1).saturating_sub(SIDE);
        let hashes8 = Self::exact_hashes::<_, SIDE>(backend, luma, stride, (width, height));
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
            backend,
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
    pub(crate) fn has_exact_copy<T: ReconSample>(
        &self,
        plane: (&[T], usize),
        (x, y, w, h): (usize, usize, usize, usize),
        valid: &dyn Fn([i32; 2]) -> bool,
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
        let cost = |dy, dx| copy_cost(self.backend, plane, (x, y, w, h), valid, (dy, dx));
        let limits = (MAX_EXACT_SCAN, MAX_EXACT_SCAN, 0);
        let score = |_, sse| u128::from(sse);
        cells
            .find(|&cell| !self.is_uniform(plane, cell, small))
            .is_some_and(|cell| {
                Self::scan_chain_rd(prev, columns, cell, limits, &cost, &score, &mut None)
            })
    }

    fn ensure_shifted<T: ReconSample, const S: usize, const GRAD: bool>(
        &self,
        luma: &[T],
        stride: usize,
        shift: u32,
    ) -> &[u32] {
        let table = match (S == SIDE, GRAD) {
            (true, false) => &self.prev8_coarse,
            (false, false) => &self.prev4_coarse,
            (true, true) => &self.prev8_grad,
            (false, true) => &self.prev4_grad,
        };
        table.get_or_init(|| {
            let hashes = crate::kernels::hash::copy_hashes::<T, S, GRAD>(
                self.backend,
                luma,
                stride,
                (self.width, self.height),
                shift,
            );
            build_prev(&hashes, (self.width + 1).saturating_sub(S), self.sb)
        })
    }

    fn exact_hashes<T: ReconSample, const N: usize>(
        backend: Option<SimdBackend>,
        luma: &[T],
        stride: usize,
        (width, height): (usize, usize),
    ) -> Vec<u32> {
        let cols = (width + 1).saturating_sub(N);
        let rows = (height + 1).saturating_sub(N);
        let mut hashes = vec![0u32; cols * rows];
        if hashes.is_empty() {
            return hashes;
        }
        let mut ring = vec![0u32; cols * N];
        let slot = |y: usize| {
            let at = y % N * cols;
            at..at + cols
        };
        crate::kernels::encode_simd!(backend, simd => {
            for y in 0..height {
                let out = &mut ring[slot(y)];
                if let Some(row) = luma.get(y * stride..y * stride + width) {
                    if N == SIDE {
                        hash_row_8(simd, row, out);
                    } else {
                        hash_row_4(simd, row, out);
                    }
                } else {
                    out.fill(0);
                }
                if y + 1 >= N {
                    let top = y + 1 - N;
                    let run = |j| &ring[slot(top + j)];
                    let dst = &mut hashes[top * cols..][..cols];
                    if N == SIDE {
                        hash_col_8(simd, core::array::from_fn(run), dst);
                    } else {
                        hash_col_4(simd, core::array::from_fn(run), dst);
                    }
                }
            }
        });
        hashes
    }

    fn ensure_prev4<T: ReconSample>(&self, luma: &[T], stride: usize) -> &[u32] {
        self.prev4.get_or_init(|| {
            let hashes = Self::exact_hashes::<_, SMALL_SIDE>(
                self.backend,
                luma,
                stride,
                (self.width, self.height),
            );
            build_prev(&hashes, self.columns4, self.sb)
        })
    }

    fn is_uniform<T: ReconSample>(
        &self,
        (luma, stride): (&[T], usize),
        (ax, ay): (usize, usize),
        small: bool,
    ) -> bool {
        let Some(block) = luma.get(ay * stride + ax..) else {
            return false;
        };
        let Some(sample) = block.first().map(|v| v.to_u16()) else {
            return false;
        };
        if small {
            ax < self.columns4
                && ay < self.rows4
                && block.len() >= (SMALL_SIDE - 1) * stride + SMALL_SIDE
                && crate::kernels::hash::uniform4(block, stride, sample)
        } else {
            self.hashes8
                .get(ay * self.columns + ax)
                .is_some_and(|&h| h == u32::from(sample).wrapping_mul(UNIFORM_8X8))
        }
    }

    fn scan_chain_with(
        prev: &[u32],
        cols: usize,
        (ax, ay): (usize, usize),
        (max_scan, max_cand, min_score): (usize, usize, u128),
        cost: &dyn Fn(i64, i64) -> Option<([i32; 2], u64)>,
        score: &dyn Fn([i32; 2], u64) -> u128,
        on_hit: &mut dyn FnMut([i32; 2], u64, u128) -> bool,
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
            if on_hit(mv, sse, rd) && rd <= min_score {
                return true;
            }
            priced += 1;
            if priced == max_cand {
                break;
            }
        }
        false
    }

    fn scan_chain_rd(
        prev: &[u32],
        cols: usize,
        (ax, ay): (usize, usize),
        limits: (usize, usize, u128),
        cost: &dyn Fn(i64, i64) -> Option<([i32; 2], u64)>,
        score: &dyn Fn([i32; 2], u64) -> u128,
        best: &mut Option<([i32; 2], u64, u128)>,
    ) -> bool {
        Self::scan_chain_with(
            prev,
            cols,
            (ax, ay),
            limits,
            cost,
            score,
            &mut |mv, sse, rd| {
                if best.is_none_or(|(_, _, best_rd)| rd < best_rd) {
                    *best = Some((mv, sse, rd));
                    true
                } else {
                    false
                }
            },
        )
    }

    /// Whether a hashed block of the luma rectangle has two sample values.
    pub(crate) fn any_non_uniform<T: ReconSample>(
        &self,
        (luma, stride): (&[T], usize),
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
    ///
    /// `price`, the reference vectors, a lambda and a shift, adds the
    /// approximate BVD and DRL rate to the cost. It also adds the matches of
    /// samples without their low `shift` bits, the same number in each call.
    pub(crate) fn search<T: ReconSample>(
        &self,
        (luma, stride): (&[T], usize),
        (x, y, w, h): (usize, usize, usize, usize),
        valid: &dyn Fn([i32; 2]) -> bool,
        small: bool,
        price: Option<(&[MotionVector], Lambda, u32)>,
    ) -> Option<([i32; 2], u64)> {
        let coarse_shift = price.map(|(_, _, shift)| shift);
        let min_score = price.map_or(0, |(_, lambda, _)| {
            RdCost {
                distortion: 0,
                rate: Bits::whole(4),
            }
            .cost(lambda)
        });
        let score = |mv, sse| match price {
            Some((refs, lambda, _)) => approx_bv_rd(mv, sse, refs, lambda),
            None => u128::from(sse),
        };
        let cost = |dy: i64, dx: i64| {
            copy_cost(self.backend, (luma, stride), (x, y, w, h), valid, (dy, dx))
        };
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
                let prev4_q = self.ensure_shifted::<_, SMALL_SIDE, false>(luma, stride, shift);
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
                    let prev4_g = self.ensure_shifted::<_, SMALL_SIDE, true>(luma, stride, shift);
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
            let prev8_q = self.ensure_shifted::<_, SIDE, false>(luma, stride, shift);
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
                let prev8_g = self.ensure_shifted::<_, SIDE, true>(luma, stride, shift);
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

#[derive(Clone, Copy)]
pub(crate) enum LumaPlane<'a> {
    Eight(&'a [u8], usize),
    Ten(&'a [u16], usize),
}

pub(crate) trait IntrabcSample: ReconSample {
    fn luma_plane(luma: &[Self], stride: usize) -> LumaPlane<'_>;
}

impl IntrabcSample for u8 {
    fn luma_plane(luma: &[Self], stride: usize) -> LumaPlane<'_> {
        LumaPlane::Eight(luma, stride)
    }
}

impl IntrabcSample for u16 {
    fn luma_plane(luma: &[Self], stride: usize) -> LumaPlane<'_> {
        LumaPlane::Ten(luma, stride)
    }
}

impl BvSearch {
    fn is_uniform_plane(&self, plane: LumaPlane<'_>, at: (usize, usize), small: bool) -> bool {
        match plane {
            LumaPlane::Eight(s, st) => self.is_uniform((s, st), at, small),
            LumaPlane::Ten(s, st) => self.is_uniform((s, st), at, small),
        }
    }

    fn ensure_prev4_plane(&self, plane: LumaPlane<'_>) -> &[u32] {
        match plane {
            LumaPlane::Eight(s, st) => self.ensure_prev4(s, st),
            LumaPlane::Ten(s, st) => self.ensure_prev4(s, st),
        }
    }

    fn ensure_shifted_plane(
        &self,
        plane: LumaPlane<'_>,
        small: bool,
        grad: bool,
        shift: u32,
    ) -> &[u32] {
        match (plane, small, grad) {
            (LumaPlane::Eight(s, st), false, false) => {
                self.ensure_shifted::<_, SIDE, false>(s, st, shift)
            }
            (LumaPlane::Ten(s, st), false, false) => {
                self.ensure_shifted::<_, SIDE, false>(s, st, shift)
            }
            (LumaPlane::Eight(s, st), true, false) => {
                self.ensure_shifted::<_, SMALL_SIDE, false>(s, st, shift)
            }
            (LumaPlane::Ten(s, st), true, false) => {
                self.ensure_shifted::<_, SMALL_SIDE, false>(s, st, shift)
            }
            (LumaPlane::Eight(s, st), false, true) => {
                self.ensure_shifted::<_, SIDE, true>(s, st, shift)
            }
            (LumaPlane::Ten(s, st), false, true) => {
                self.ensure_shifted::<_, SIDE, true>(s, st, shift)
            }
            (LumaPlane::Eight(s, st), true, true) => {
                self.ensure_shifted::<_, SMALL_SIDE, true>(s, st, shift)
            }
            (LumaPlane::Ten(s, st), true, true) => {
                self.ensure_shifted::<_, SMALL_SIDE, true>(s, st, shift)
            }
        }
    }

    fn copy_metric_plane(
        &self,
        plane: LumaPlane<'_>,
        rect: (usize, usize, usize, usize),
        valid: &dyn Fn([i32; 2]) -> bool,
        step: (i64, i64),
        dc_invariant: bool,
    ) -> Option<([i32; 2], u64)> {
        match (plane, dc_invariant) {
            (LumaPlane::Eight(s, st), false) => copy_cost(self.backend, (s, st), rect, valid, step),
            (LumaPlane::Ten(s, st), false) => copy_cost(self.backend, (s, st), rect, valid, step),
            (LumaPlane::Eight(s, st), true) => {
                copy_dc_sse(self.backend, (s, st), rect, valid, step)
            }
            (LumaPlane::Ten(s, st), true) => copy_dc_sse(self.backend, (s, st), rect, valid, step),
        }
    }

    /// Multi-seed whole-sample search collecting up to `max_seeds` distinct-region
    /// candidates across spatial/BVP seeds, exact hashes, shifted/gradient fallbacks,
    /// and a compact `+-2` diamond polish of the top seeds.
    pub(crate) fn search_candidates<T: IntrabcSample>(
        &self,
        (luma, stride): (&[T], usize),
        rect: (usize, usize, usize, usize),
        valid: &dyn Fn([i32; 2]) -> bool,
        opts: (bool, usize, bool),
        rd: (&[MotionVector], Lambda, u32),
        tol_bd: u64,
    ) -> Vec<([i32; 2], u64)> {
        self.search_candidates_slices(T::luma_plane(luma, stride), rect, valid, opts, rd, tol_bd)
    }

    #[inline(never)]
    fn search_candidates_slices(
        &self,
        plane: LumaPlane<'_>,
        (x, y, w, h): (usize, usize, usize, usize),
        valid: &dyn Fn([i32; 2]) -> bool,
        (small, max_seeds, force_integer_mv): (bool, usize, bool),
        (refs, lambda, shift): (&[MotionVector], Lambda, u32),
        tol_bd: u64,
    ) -> Vec<([i32; 2], u64)> {
        if (w < SIDE || h < SIDE) && !small {
            return Vec::new();
        }
        let min_score = RdCost {
            distortion: 0,
            rate: Bits::whole(4),
        }
        .cost(lambda);
        let score = |mv, sse| approx_bv_rd(mv, sse, refs, lambda);
        let cost =
            |dy: i64, dx: i64| self.copy_metric_plane(plane, (x, y, w, h), valid, (dy, dx), false);
        let mut pool = SeedPool::new(max_seeds);
        let _ = force_integer_mv;
        let ref_sse_cap = ((w * h) as u64).saturating_mul(256 << (shift.saturating_sub(4) * 2));
        for &r in refs.iter().take(8) {
            let whole = lower_whole_pel(r);
            if let Some((mv, sse)) = cost(i64::from(whole[0] / 8), i64::from(whole[1] / 8))
                && sse <= ref_sse_cap
            {
                pool.push(mv, sse, score(mv, sse));
            }
        }
        let max_coarse_sse = ((w * h) as u64).saturating_mul(256 << (shift.saturating_sub(4) * 2));
        let collect_exact = |pool: &mut SeedPool,
                             prev: &[u32],
                             cols: usize,
                             rows: usize,
                             (ox, oy): (usize, usize),
                             is_small: bool,
                             limits: (usize, usize, u128),
                             sse_cap: u64| {
            let (ax, ay) = (x + ox, y + oy);
            if ax >= cols || ay >= rows || self.is_uniform_plane(plane, (ax, ay), is_small) {
                return false;
            }
            Self::scan_chain_with(
                prev,
                cols,
                (ax, ay),
                limits,
                &cost,
                &score,
                &mut |mv, sse, rd| {
                    if sse <= sse_cap {
                        pool.push(mv, sse, rd);
                    }
                    pool.is_saturated_exact()
                },
            )
        };
        if w < SIDE || h < SIDE {
            let prev4 = self.ensure_prev4_plane(plane);
            if w >= SMALL_SIDE && h >= SMALL_SIDE {
                for oy in (0..=h - SMALL_SIDE).step_by(SMALL_SIDE) {
                    for ox in (0..=w - SMALL_SIDE).step_by(SMALL_SIDE) {
                        if collect_exact(
                            &mut pool,
                            prev4,
                            self.columns4,
                            self.rows4,
                            (ox, oy),
                            true,
                            (MAX_SCAN, MAX_CANDIDATES, min_score),
                            u64::MAX,
                        ) {
                            return pool.into_vec();
                        }
                    }
                }
            }
            let (ax, ay) = (x & !(SIDE - 1), y & !(SIDE - 1));
            if ax < self.columns && ay < self.rows {
                Self::scan_chain_with(
                    &self.prev,
                    self.columns,
                    (ax, ay),
                    (MAX_SCAN, MAX_CANDIDATES, min_score),
                    &cost,
                    &score,
                    &mut |mv, sse, rd| {
                        pool.push(mv, sse, rd);
                        pool.is_saturated_exact()
                    },
                );
            }
            if pool.best_sse().is_none_or(|s| s > tol_bd) && w >= SMALL_SIDE && h >= SMALL_SIDE {
                let prev4_q = self.ensure_shifted_plane(plane, true, false, shift);
                for oy in (0..=h - SMALL_SIDE).step_by(SMALL_SIDE) {
                    for ox in (0..=w - SMALL_SIDE).step_by(SMALL_SIDE) {
                        if collect_exact(
                            &mut pool,
                            prev4_q,
                            self.columns4,
                            self.rows4,
                            (ox, oy),
                            true,
                            (MAX_SCAN_COARSE, MAX_CANDIDATES_COARSE, min_score),
                            max_coarse_sse,
                        ) {
                            break;
                        }
                    }
                }
                if pool.best_sse().is_none_or(|s| s > tol_bd) {
                    let prev4_g = self.ensure_shifted_plane(plane, true, true, shift);
                    for oy in (0..=h - SMALL_SIDE).step_by(SMALL_SIDE) {
                        for ox in (0..=w - SMALL_SIDE).step_by(SMALL_SIDE) {
                            if collect_exact(
                                &mut pool,
                                prev4_g,
                                self.columns4,
                                self.rows4,
                                (ox, oy),
                                true,
                                (MAX_SCAN_COARSE, MAX_CANDIDATES_COARSE, min_score),
                                max_coarse_sse,
                            ) {
                                break;
                            }
                        }
                    }
                }
            }
        } else if x < self.columns && y < self.rows {
            let exact_done = collect_exact(
                &mut pool,
                &self.prev,
                self.columns,
                self.rows,
                (0, 0),
                false,
                (MAX_SCAN, MAX_CANDIDATES, min_score),
                u64::MAX,
            );
            if !exact_done && (w > SIDE || h > SIDE || self.is_uniform_plane(plane, (x, y), false))
            {
                let probes = hash_probes(w, h);
                for &(ox, oy) in &probes {
                    if ox + SIDE <= w
                        && oy + SIDE <= h
                        && collect_exact(
                            &mut pool,
                            &self.prev,
                            self.columns,
                            self.rows,
                            (ox, oy),
                            false,
                            (SUB_MAX_SCAN, SUB_MAX_CANDIDATES, min_score),
                            u64::MAX,
                        )
                    {
                        break;
                    }
                }
            }
            if pool.best_sse().is_none_or(|s| s > tol_bd) {
                let prev8_q = self.ensure_shifted_plane(plane, false, false, shift);
                collect_exact(
                    &mut pool,
                    prev8_q,
                    self.columns,
                    self.rows,
                    (0, 0),
                    false,
                    (MAX_SCAN_COARSE, MAX_CANDIDATES_COARSE, min_score),
                    max_coarse_sse,
                );
                if pool.best_sse().is_none_or(|s| s > tol_bd) {
                    let prev8_g = self.ensure_shifted_plane(plane, false, true, shift);
                    collect_exact(
                        &mut pool,
                        prev8_g,
                        self.columns,
                        self.rows,
                        (0, 0),
                        false,
                        (MAX_SCAN_COARSE, MAX_CANDIDATES_COARSE, min_score),
                        max_coarse_sse,
                    );
                }
            }
        }
        pool.polish_diamond(&cost, &score);
        if let Some((best_mv, best_sse)) = pool.best()
            && best_sse > 0
        {
            let refined = refine_rd((best_mv, best_sse), min_score, cost, score);
            pool.push(refined.0, refined.1, score(refined.0, refined.1));
        }
        pool.into_vec()
    }

    /// Searches the DC-invariant gradient hash chain returning up to 2
    /// distinct-region brightness-shifted copies for § 7.13.3.26 `morph_pred`.
    pub(crate) fn search_morph_candidates<T: IntrabcSample>(
        &self,
        (luma, stride): (&[T], usize),
        rect: (usize, usize, usize, usize),
        valid: &dyn Fn([i32; 2]) -> bool,
        small: bool,
        shift: u32,
        price: Option<(&[MotionVector], Lambda)>,
    ) -> Vec<([i32; 2], u64)> {
        self.search_morph_candidates_slices(
            T::luma_plane(luma, stride),
            rect,
            valid,
            small,
            shift,
            price,
        )
    }

    #[inline(never)]
    fn search_morph_candidates_slices(
        &self,
        plane: LumaPlane<'_>,
        (x, y, w, h): (usize, usize, usize, usize),
        valid: &dyn Fn([i32; 2]) -> bool,
        small: bool,
        shift: u32,
        price: Option<(&[MotionVector], Lambda)>,
    ) -> Vec<([i32; 2], u64)> {
        let is_small = w < SIDE || h < SIDE;
        let side = if is_small { SMALL_SIDE } else { SIDE };
        if (is_small && !small) || w < side || h < side {
            return Vec::new();
        }
        let min_score = price.map_or(0, |(_, l)| {
            RdCost {
                distortion: 0,
                rate: Bits::whole(4),
            }
            .cost(l)
        });
        let score = |mv, s| price.map_or_else(|| u128::from(s), |(r, l)| approx_bv_rd(mv, s, r, l));
        let cost =
            |dy: i64, dx: i64| self.copy_metric_plane(plane, (x, y, w, h), valid, (dy, dx), true);
        let (prev, cols, rows) = if is_small {
            (
                self.ensure_shifted_plane(plane, true, true, shift),
                self.columns4,
                self.rows4,
            )
        } else {
            (
                self.ensure_shifted_plane(plane, false, true, shift),
                self.columns,
                self.rows,
            )
        };
        let mut pool = SeedPool::new(2);
        let probes = [(0, 0), (w - side, h - side), (w - side, 0), (0, h - side)];
        for (i, &(ox, oy)) in probes.iter().enumerate() {
            let (ax, ay) = (x + ox, y + oy);
            if probes[..i].contains(&(ox, oy)) || ax >= cols || ay >= rows {
                continue;
            }
            if !self.is_uniform_plane(plane, (ax, ay), is_small)
                && Self::scan_chain_with(
                    prev,
                    cols,
                    (ax, ay),
                    (MAX_SCAN_COARSE, MAX_CANDIDATES_COARSE, min_score),
                    &cost,
                    &score,
                    &mut |mv, sse, rd| {
                        pool.push(mv, sse, rd);
                        false
                    },
                )
            {
                break;
            }
        }
        pool.into_vec()
    }

    /// Searches the DC-invariant gradient hash chain for a brightness-shifted
    /// copy of `(x, y, w, h)` for § 7.13.3.26 `morph_pred`, scored by
    /// mean-removed squared error.
    #[cfg(test)]
    pub(crate) fn search_morph<T: IntrabcSample>(
        &self,
        luma: (&[T], usize),
        rect: (usize, usize, usize, usize),
        valid: &dyn Fn([i32; 2]) -> bool,
        small: bool,
        shift: u32,
        price: Option<(&[MotionVector], Lambda)>,
    ) -> Option<([i32; 2], u64)> {
        self.search_morph_candidates(luma, rect, valid, small, shift, price)
            .into_iter()
            .next()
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
pub(crate) fn copy_cost<T: ReconSample>(
    backend: Option<SimdBackend>,
    (luma, stride): (&[T], usize),
    (x, y, w, h): (usize, usize, usize, usize),
    valid: &dyn Fn([i32; 2]) -> bool,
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
    Some((
        mv,
        kernels().sse(backend, (block, stride), (source, stride), dims),
    ))
}

/// The vector and mean-removed (DC-invariant) squared error of the copy
/// `(dy, dx)` samples away, matching § 7.13.3.26 `morph_pred`.
fn copy_dc_sse<T: ReconSample>(
    backend: Option<SimdBackend>,
    (luma, stride): (&[T], usize),
    (x, y, w, h): (usize, usize, usize, usize),
    valid: &dyn Fn([i32; 2]) -> bool,
    (dy, dx): (i64, i64),
) -> Option<([i32; 2], u64)> {
    let area = u64::try_from(w.checked_mul(h)?).ok().filter(|&a| a > 0)?;
    let (sy, sx) = (y as i64 + dy, x as i64 + dx);
    let mv = [i32::try_from(dy * 8).ok()?, i32::try_from(dx * 8).ok()?];
    if sy < 0 || sx < 0 || !valid(mv) {
        return None;
    }
    let need = (h - 1) * stride + w;
    let block = luma.get(y * stride + x..).filter(|b| b.len() >= need)?;
    let source = luma
        .get(sy as usize * stride + sx as usize..)
        .filter(|s| s.len() >= need)?;
    let (sum_d, sum_sq) = crate::kernels::copy_moments(backend, block, source, stride, (w, h));
    let mean_term = u128::from(sum_d.unsigned_abs()).pow(2) / u128::from(area);
    Some((
        mv,
        sum_sq.saturating_sub(u64::try_from(mean_term).unwrap_or(u64::MAX)),
    ))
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
    match syntax.without_cdf_journal(|syntax| {
        syntax.write_intrabc_with_refs(
            leaf,
            IntrabcModes {
                bv,
                drl,
                morph: false,
            },
            refs,
            &mut sink,
        )
    }) {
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
    crate::sort_small(order);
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

/// Appends the IntraBC candidate `(bv, drl, morph)` to `out` without duplicates.
fn push_intrabc_mode(bv: MotionVector, drl: usize, morph: bool, out: &mut Vec<LeafChoice>) {
    let cand = LeafChoice::intrabc(IntrabcModes { bv, drl, morph });
    if !out.contains(&cand) {
        out.push(cand);
    }
}

struct SeedPool {
    items: [([i32; 2], u64, u128); 8],
    len: usize,
    cap: usize,
}

impl SeedPool {
    fn new(max_seeds: usize) -> Self {
        Self {
            items: [([0, 0], u64::MAX, u128::MAX); 8],
            len: 0,
            cap: max_seeds.clamp(1, 8),
        }
    }

    fn best(&self) -> Option<([i32; 2], u64)> {
        (self.len > 0).then_some((self.items[0].0, self.items[0].1))
    }

    fn best_sse(&self) -> Option<u64> {
        (self.len > 0).then_some(self.items[0].1)
    }

    fn is_saturated_exact(&self) -> bool {
        self.len >= self.cap && self.items[self.cap - 1].1 == 0
    }

    fn push(&mut self, mv: [i32; 2], sse: u64, rd: u128) {
        if let Some(slot) = self.items[..self.len]
            .iter_mut()
            .find(|e| (e.0[0] - mv[0]).abs() <= 16 && (e.0[1] - mv[1]).abs() <= 16)
        {
            if (rd, sse) < (slot.2, slot.1) {
                *slot = (mv, sse, rd);
                self.sort();
            }
            return;
        }
        if self.len < self.cap {
            self.items[self.len] = (mv, sse, rd);
            self.len += 1;
            self.sort();
        } else if (rd, sse) < (self.items[self.cap - 1].2, self.items[self.cap - 1].1) {
            self.items[self.cap - 1] = (mv, sse, rd);
            self.sort();
        }
    }

    fn sort(&mut self) {
        self.items[..self.len].sort_unstable_by_key(|e| (e.2, e.1));
    }

    fn polish_diamond(
        &mut self,
        cost: &dyn Fn(i64, i64) -> Option<([i32; 2], u64)>,
        score: &dyn Fn([i32; 2], u64) -> u128,
    ) {
        const DIAMOND: [(i64, i64); 8] = [
            (-1, 0),
            (1, 0),
            (0, -1),
            (0, 1),
            (-2, 0),
            (2, 0),
            (0, -2),
            (0, 2),
        ];
        let count = self.len.min(4);
        let mut seeds = [([0i32; 2], 0u64); 4];
        for i in 0..count {
            seeds[i] = (self.items[i].0, self.items[i].1);
        }
        for &(seed_mv, sse) in &seeds[..count] {
            if sse == 0 {
                continue;
            }
            let (r, c) = (i64::from(seed_mv[0] / 8), i64::from(seed_mv[1] / 8));
            for &(dy, dx) in &DIAMOND {
                if let Some((mv, found_sse)) = cost(r + dy, c + dx) {
                    self.push(mv, found_sse, score(mv, found_sse));
                }
            }
        }
    }

    fn into_vec(self) -> Vec<([i32; 2], u64)> {
        self.items[..self.len]
            .iter()
            .map(|&(mv, sse, _)| (mv, sse))
            .collect()
    }
}

const fn hash_probes(w: usize, h: usize) -> [(usize, usize); 7] {
    [
        (SIDE, 0),
        (SIDE * 2, 0),
        (0, SIDE),
        (w.saturating_sub(SIDE), h.saturating_sub(SIDE)),
        (
            (w.saturating_sub(SIDE) / 2) & !(SIDE - 1),
            (h.saturating_sub(SIDE) / 2) & !(SIDE - 1),
        ),
        (w.saturating_sub(SIDE), 0),
        (0, h.saturating_sub(SIDE)),
    ]
}

const fn lower_whole_pel(mv: MotionVector) -> [i32; 2] {
    [(mv.row / 8) * 8, (mv.col / 8) * 8]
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
pub(crate) fn approx_bv_rd(mv: [i32; 2], sse: u64, refs: &[MotionVector], lambda: Lambda) -> u128 {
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

/// The copy of the lowest approximate cost against `refs` that steps from
/// `seed_mv`, `refs` and usual distances reach; `None` when `valid` accepts
/// none of them.
pub(crate) fn step_search<T: ReconSample>(
    backend: Option<SimdBackend>,
    (luma, stride): (&[T], usize),
    rect: (usize, usize, usize, usize),
    valid: &dyn Fn([i32; 2]) -> bool,
    (refs, lambda): (&[MotionVector], Lambda),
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
        if let Some((mv, sse)) = copy_cost(backend, (luma, stride), rect, valid, (dy, dx)) {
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
            if let Some((mv, sse)) = copy_cost(backend, (luma, stride), rect, valid, (ny, nx)) {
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

pub(crate) fn nearest_drl(bv: MotionVector, refs: &[MotionVector]) -> usize {
    (0..refs.len())
        .min_by_key(|&i| {
            (bv.row - refs[i].row).unsigned_abs() + (bv.col - refs[i].col).unsigned_abs()
        })
        .unwrap_or(0)
}

fn resolve_drl(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    bv: MotionVector,
    refs: &IntrabcRefMvs,
    use_rate: bool,
) -> Result<Option<usize>> {
    if use_rate {
        Ok(best_drl_for_refs(syntax, leaf, bv, refs)?.map(|(drl, _)| drl))
    } else {
        Ok(Some(nearest_drl(bv, refs)))
    }
}

#[derive(Clone, Copy)]
struct MorphEvalCtx<'a> {
    search: &'a BvSearch,
    leaf: &'a LeafBlock,
    vectors: &'a IntrabcVectors,
    rect: (usize, usize, usize, usize),
    small: bool,
    subpel: bool,
    force_integer_mv: bool,
    drl_bits: u8,
}

#[inline(never)]
fn eval_morph_candidates(
    syntax: &mut IntraTileSyntax,
    ctx: MorphEvalCtx<'_>,
    refs: &IntrabcRefMvs,
    whole_winners: &[MotionVector],
    (bd, lambda): (BitDepth, Lambda),
    out: &mut Vec<LeafChoice>,
) -> Result<()> {
    let MorphEvalCtx {
        search,
        leaf,
        vectors,
        rect,
        small,
        subpel,
        force_integer_mv,
        drl_bits,
    } = ctx;
    if !syntax.intrabc_morph_coded() {
        return Ok(());
    }
    let avail = (
        leaf.row4() > syntax.tile_ranges().0.start,
        leaf.col4() > syntax.tile_ranges().1.start,
    );
    let mut seeds: [Option<MotionVector>; 4] = [None; 4];
    let mut nseeds = 0usize;
    let mut add_seed = |bv: MotionVector| {
        if nseeds < 4 && vectors.morph_valid(bv) && !seeds[..nseeds].contains(&Some(bv)) {
            seeds[nseeds] = Some(bv);
            nseeds += 1;
        }
    };
    for &bv in whole_winners.iter().take(2) {
        add_seed(bv);
    }
    let morph_valid = |[row, col]: [i32; 2]| {
        let bv = MotionVector { row, col };
        vectors.valid(bv) && vectors.morph_valid(bv)
    };
    let grad_hits = syntax.samples.bv_search_morph_candidates(
        search,
        rect,
        &morph_valid,
        small,
        (drl_bits > 0).then_some((&refs[..], lambda)),
    )?;
    for ([row, col], _) in grad_hits {
        add_seed(MotionVector { row, col });
    }
    let mut winning: [(u128, MotionVector); 2] = [(u128::MAX, MotionVector::ZERO); 2];
    let mut nwin = 0usize;
    let price_morph = |bv: MotionVector, sse: u64| {
        let bvd = refs
            .iter()
            .enumerate()
            .map(|(i, &r)| approx_bvd_bits(bv, r) + (i as u32) * 2)
            .min()
            .unwrap_or(8);
        RdCost {
            distortion: sse,
            rate: Bits::whole(bvd + 2),
        }
        .cost(lambda)
    };
    for &seed_opt in &seeds[..nseeds] {
        let Some(seed) = seed_opt else {
            continue;
        };
        let best_cand = syntax
            .samples
            .bv_morph_eval(rect, [seed.row, seed.col], avail)?;
        if let Some(ref c) = best_cand
            && c.passes_gate(bd, lambda)
        {
            let mut best_bv = seed;
            let mut best_j = price_morph(best_bv, c.morph_sse);
            for [dy, dx] in [[-8, 0], [8, 0], [0, -8], [0, 8]] {
                let moved = [seed.row + dy, seed.col + dx];
                if morph_valid(moved)
                    && let Some(mc) = syntax.samples.bv_morph_eval(rect, moved, avail)?
                    && mc.passes_gate(bd, lambda)
                {
                    let mbv = MotionVector {
                        row: moved[0],
                        col: moved[1],
                    };
                    let mj = price_morph(mbv, mc.morph_sse);
                    if mj < best_j {
                        best_j = mj;
                        best_bv = mbv;
                    }
                }
            }
            if subpel && !force_integer_mv && rect.2 * rect.3 <= 4096 {
                let base_sse = syntax
                    .samples
                    .bv_sse(rect, [best_bv.row, best_bv.col])?
                    .unwrap_or(u64::MAX);
                let refined = syntax.samples.bv_refine_rd(
                    rect,
                    &morph_valid,
                    ([best_bv.row, best_bv.col], base_sse),
                    Some((refs, lambda, Bits::whole(1))),
                    1,
                )?;
                if refined.0 != [best_bv.row, best_bv.col]
                    && let Some(rc) = syntax.samples.bv_morph_eval(rect, refined.0, avail)?
                    && rc.passes_gate(bd, lambda)
                {
                    let rbv = MotionVector {
                        row: refined.0[0],
                        col: refined.0[1],
                    };
                    let rj = price_morph(rbv, rc.morph_sse);
                    if rj < best_j {
                        best_j = rj;
                        best_bv = rbv;
                    }
                }
            }
            if !winning[..nwin].iter().any(|&(_, bv)| bv == best_bv) {
                if nwin < 2 {
                    winning[nwin] = (best_j, best_bv);
                    nwin += 1;
                    winning[..nwin].sort_unstable_by_key(|x| x.0);
                } else if best_j < winning[1].0 {
                    winning[1] = (best_j, best_bv);
                    winning.sort_unstable_by_key(|x| x.0);
                }
            }
        }
    }
    for &(_, bv) in &winning[..nwin] {
        if let Some(drl) = resolve_drl(syntax, leaf, bv, refs, drl_bits > 0)? {
            push_intrabc_mode(bv, drl, true, out);
        }
    }
    Ok(())
}

#[inline(never)]
fn intrabc_choices_natural(
    syntax: &mut IntraTileSyntax,
    search: &BvSearch,
    leaf: &LeafBlock,
    vectors: &IntrabcVectors,
    (small, subpel, morph, drl_bits): (bool, bool, bool, u8),
    lambda: Lambda,
    out: &mut Vec<LeafChoice>,
) -> Result<()> {
    let rect = leaf_rect(leaf)?;
    let (_, _, w, h) = rect;
    if !small && (w < SIDE || h < SIDE) {
        return Ok(());
    }
    let valid = |[row, col]: [i32; 2]| vectors.valid(MotionVector { row, col });
    let refs = syntax.intrabc_stack(leaf)?;
    let price = (drl_bits > 0).then_some((&refs[..], lambda));
    let mut cands: Vec<(MotionVector, usize)> = Vec::with_capacity(5);
    let push_bv = |syntax: &mut IntraTileSyntax,
                   cands: &mut Vec<(MotionVector, usize)>,
                   bv: MotionVector|
     -> Result<()> {
        if cands.iter().all(|&(seen, _)| seen != bv)
            && let Some(drl) = resolve_drl(syntax, leaf, bv, &refs, drl_bits > 0)?
        {
            cands.push((bv, drl));
        }
        Ok(())
    };
    let mut hash_exact = false;
    let mut hash_seed = None;
    if let Some(mut best) = syntax
        .samples
        .bv_search(search, rect, &valid, small, price)?
    {
        hash_exact = best.1 == 0;
        hash_seed = Some(best.0);
        let whole = best.0;
        if subpel && best.1 != 0 {
            best = syntax.samples.bv_refine(rect, &valid, best)?;
        }
        let ([row, col], _) = best;
        #[cfg(test)]
        let [row, col] = quarter_moved([row, col], &valid);
        push_bv(syntax, &mut cands, MotionVector { row, col })?;
        if subpel && best.0 != whole {
            push_bv(
                syntax,
                &mut cands,
                MotionVector {
                    row: whole[0],
                    col: whole[1],
                },
            )?;
        }
    }
    let mut best_ref: Option<(u128, MotionVector, usize)> = None;
    if drl_bits > 0 {
        for (idx, &bv) in refs.iter().enumerate() {
            if !vectors.valid(bv)
                || refs[..idx].contains(&bv)
                || cands.first().is_some_and(|&(hash_bv, _)| hash_bv == bv)
            {
                continue;
            }
            let Some(sse) = syntax.samples.bv_sse(rect, [bv.row, bv.col])? else {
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
    }
    let area_sse_ok = best_ref.is_some_and(|(j, ..)| j == 0);
    if drl_bits > 0
        && !hash_exact
        && !area_sse_ok
        && (small || (w >= SIDE && h >= SIDE))
        && let Some(mut best) =
            syntax
                .samples
                .bv_step_search(search, rect, &valid, (&refs, lambda), hash_seed)?
    {
        let whole = best.0;
        if subpel && best.1 != 0 {
            best = syntax.samples.bv_refine(rect, &valid, best)?;
        }
        for [row, col] in [best.0, whole] {
            let bv = MotionVector { row, col };
            if best_ref.is_none_or(|(_, rbv, _)| rbv != bv) {
                push_bv(syntax, &mut cands, bv)?;
            }
            if !subpel || best.0 == whole {
                break;
            }
        }
    }
    for &(bv, drl) in &cands {
        push_intrabc_mode(bv, drl, false, out);
    }
    if let Some((_, bv, drl)) = best_ref {
        push_intrabc_mode(bv, drl, false, out);
    }
    if morph && syntax.intrabc_morph_coded() {
        for &(bv, drl) in &cands {
            if vectors.morph_valid(bv) {
                push_intrabc_mode(bv, drl, true, out);
            }
        }
        if let Some((_, bv, drl)) = best_ref
            && vectors.morph_valid(bv)
        {
            push_intrabc_mode(bv, drl, true, out);
        }
        if !hash_exact
            && let Some(([row, col], _)) = syntax.samples.bv_search_morph(
                search,
                rect,
                &|[row, col]| {
                    let bv = MotionVector { row, col };
                    vectors.valid(bv) && vectors.morph_valid(bv)
                },
                small,
                price,
            )?
        {
            let bv = MotionVector { row, col };
            if let Some(drl) = resolve_drl(syntax, leaf, bv, &refs, drl_bits > 0)? {
                push_intrabc_mode(bv, drl, true, out);
            }
        }
    }
    Ok(())
}

/// Appends the IntraBC candidates of `leaf` in a frame whose block hashes
/// `coder` holds into `out`: up to top-2 refined whole/subpel distinct-region
/// multi-seed matches, zero-BVD DRL references when `drl_bits > 0`, whole-pel
/// `step_search` when no near-exact match exists, and causal `CurrFrame`
/// template-OLS `morph_pred = 1` candidates when gated cleanly.
#[inline(never)]
pub(crate) fn intrabc_choices(
    syntax: &mut IntraTileSyntax,
    coder: &SourceResidualCoder<'_>,
    leaf: &LeafBlock,
    (small, subpel, morph, drl_bits): (bool, bool, bool, u8),
    lambda: Lambda,
    out: &mut Vec<LeafChoice>,
) -> Result<()> {
    let Some(search) = coder.intrabc else {
        return Ok(());
    };
    let Some(vectors) = syntax.intrabc_vectors(leaf) else {
        return Ok(());
    };
    if (!subpel && !morph)
        || (!coder.allow_screen_content_tools && coder.screen_class == FrameScreenClass::Natural)
    {
        return intrabc_choices_natural(
            syntax,
            search,
            leaf,
            &vectors,
            (small, subpel, morph, drl_bits),
            lambda,
            out,
        );
    }
    let rect = leaf_rect(leaf)?;
    let (_, _, w, h) = rect;
    if !small && (w < SIDE || h < SIDE) {
        return Ok(());
    }
    let valid = |[row, col]: [i32; 2]| vectors.valid(MotionVector { row, col });
    let refs = syntax.intrabc_stack(leaf)?;
    let force_integer_mv = syntax.intrabc_force_integer_mv();
    let bd = coder.bit_depth;
    let bd_shift = 2 * u32::from(bd.bits() - 8);
    let area = (w * h) as u64;
    let tol_bd = area << bd_shift;
    let subpel_active = subpel && !force_integer_mv && area <= 4096;

    let seeds = syntax.samples.bv_candidates(
        search,
        rect,
        &valid,
        (small, 4, force_integer_mv),
        (&refs, lambda),
        tol_bd,
    )?;
    let best_seed = seeds.first().copied();
    let hash_exact = best_seed.is_some_and(|(_, sse)| sse == 0);
    let mut cands: Vec<(MotionVector, usize)> = Vec::with_capacity(6);
    let mut whole_winners = [MotionVector::ZERO; 2];
    let mut n_whole = 0usize;
    let push_bv = |syntax: &mut IntraTileSyntax,
                   cands: &mut Vec<(MotionVector, usize)>,
                   bv: MotionVector|
     -> Result<()> {
        if cands.iter().all(|&(seen, _)| seen != bv)
            && let Some(drl) = resolve_drl(syntax, leaf, bv, &refs, drl_bits > 0)?
        {
            cands.push((bv, drl));
        }
        Ok(())
    };

    for seed in seeds.iter().copied().take(2) {
        if n_whole < 2 {
            whole_winners[n_whole] = MotionVector {
                row: seed.0[0],
                col: seed.0[1],
            };
            n_whole += 1;
        }
        let refined = if subpel_active && seed.1 > 0 {
            if refs.is_empty() {
                syntax.samples.bv_refine(rect, &valid, seed)?
            } else {
                syntax.samples.bv_refine_rd(
                    rect,
                    &valid,
                    seed,
                    Some((&refs, lambda, Bits::whole(1))),
                    2,
                )?
            }
        } else {
            seed
        };
        let ([row, col], _) = refined;
        #[cfg(test)]
        let [row, col] = quarter_moved([row, col], &valid);
        let refined_bv = MotionVector { row, col };
        push_bv(syntax, &mut cands, refined_bv)?;
        if subpel_active && refined.0 != seed.0 {
            let whole_bv = MotionVector {
                row: seed.0[0],
                col: seed.0[1],
            };
            push_bv(syntax, &mut cands, whole_bv)?;
        }
    }

    let mut best_ref: Option<(u128, MotionVector, usize)> = None;
    if drl_bits > 0 {
        for (idx, &bv) in refs.iter().enumerate() {
            if !vectors.valid(bv)
                || refs[..idx].contains(&bv)
                || cands.first().is_some_and(|&(hash_bv, _)| hash_bv == bv)
            {
                continue;
            }
            let Some(sse) = syntax.samples.bv_sse(rect, [bv.row, bv.col])? else {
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
    }

    let area_sse_ok = best_ref.is_some_and(|(j, ..)| j == 0);
    let need_step = !hash_exact
        && !area_sse_ok
        && best_seed.is_none_or(|(_, s)| s > tol_bd)
        && (small || (w >= SIDE && h >= SIDE));
    if need_step
        && let Some(step) = syntax.samples.bv_step_search(
            search,
            rect,
            &valid,
            (&refs, lambda),
            best_seed.map(|s| s.0),
        )?
    {
        let keep_step =
            drl_bits > 0 || !seeds.is_empty() || step.1 <= area.saturating_mul(256 << bd_shift);
        if keep_step {
            let refined = if subpel_active && step.1 > 0 {
                syntax.samples.bv_refine_rd(
                    rect,
                    &valid,
                    step,
                    Some((&refs, lambda, Bits::whole(1))),
                    2,
                )?
            } else {
                step
            };
            for [row, col] in [refined.0, step.0] {
                let bv = MotionVector { row, col };
                if best_ref.is_none_or(|(_, rbv, _)| rbv != bv) {
                    push_bv(syntax, &mut cands, bv)?;
                }
                if !subpel_active || refined.0 == step.0 {
                    break;
                }
            }
        }
    }

    #[cfg(test)]
    if FORCE_MORPH.get() && morph && syntax.intrabc_morph_coded() {
        for (bv, drl) in &cands {
            if vectors.morph_valid(*bv) {
                push_intrabc_mode(*bv, *drl, true, out);
            }
        }
        if let Some((_, bv, drl)) = best_ref
            && vectors.morph_valid(bv)
        {
            push_intrabc_mode(bv, drl, true, out);
        }
        if !hash_exact {
            let hits = syntax.samples.bv_search_morph_candidates(
                search,
                rect,
                &|[row, col]| {
                    let bv = MotionVector { row, col };
                    vectors.valid(bv) && vectors.morph_valid(bv)
                },
                small,
                (drl_bits > 0).then_some((&refs[..], lambda)),
            )?;
            for ([row, col], _) in hits {
                let bv = MotionVector { row, col };
                if let Some(drl) = resolve_drl(syntax, leaf, bv, &refs, drl_bits > 0)? {
                    push_intrabc_mode(bv, drl, true, out);
                }
            }
        }
        return Ok(());
    }

    for (bv, drl) in cands {
        push_intrabc_mode(bv, drl, false, out);
    }
    if let Some((_, bv, drl)) = best_ref {
        push_intrabc_mode(bv, drl, false, out);
    }
    if morph && !hash_exact {
        eval_morph_candidates(
            syntax,
            MorphEvalCtx {
                search,
                leaf,
                vectors: &vectors,
                rect,
                small,
                subpel,
                force_integer_mv,
                drl_bits,
            },
            &refs,
            &whole_winners[..n_whole],
            (bd, lambda),
            out,
        )?;
    }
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
fn quarter_moved(bv: [i32; 2], valid: &dyn Fn([i32; 2]) -> bool) -> [i32; 2] {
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
    use splot_recon::BitDepth;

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
        let found = search.search((&plane, 11), (0, 9, 8, 8), &|_| true, false, None);
        assert_eq!(found, Some(([-9 * 8, 0], 0)));
    }

    #[test]
    fn finds_the_exact_earlier_copy() {
        let plane = plane();
        let search = BvSearch::new(&plane, 64, (64, 32), 64);
        let found = search.search((&plane, 64), (40, 20, 16, 8), &|_| true, false, None);
        assert_eq!(found, Some(([-16 * 8, -32 * 8], 0)));
    }

    #[test]
    fn keeps_the_first_of_two_exact_copies() {
        let mut plane = plane();
        plane[(12 + 7) * 64 + 24 + 15] = plane[(4 + 7) * 64 + 8 + 15];
        let search = BvSearch::new(&plane, 64, (64, 32), 64);
        let found = search.search((&plane, 64), (40, 20, 16, 8), &|_| true, false, None);
        assert_eq!(found, Some(([-8 * 8, -16 * 8], 0)));
    }

    /// Without the exact copy, the hash of the top-left 8x8 still finds the
    /// near copy, whose squared error is the one changed sample.
    #[test]
    fn falls_back_to_valid_near_copies() {
        let plane = plane();
        let search = BvSearch::new(&plane, 64, (64, 32), 64);
        let found = search.search(
            (&plane, 64),
            (40, 20, 16, 8),
            &|mv| mv[0] != -16 * 8,
            false,
            None,
        );
        assert_eq!(found, Some(([-8 * 8, -16 * 8], 1)));
        assert_eq!(
            search.search((&plane, 64), (40, 20, 16, 8), &|_| false, false, None),
            None
        );
        assert_eq!(
            search.search((&plane, 64), (40, 20, 4, 8), &|_| true, false, None),
            None
        );
    }

    #[test]
    fn handles_uniform_and_low_zero_bit_planes() {
        let flat = vec![128u16; 64 * 32];
        let search = BvSearch::new(&flat, 64, (64, 32), 64);
        assert!(search.is_uniform((&flat, 64), (60, 28), true));
        assert!(!search.is_uniform((&flat[..flat.len() - 1], 64), (60, 28), true));
        let mut varied = flat.clone();
        for row in 0..4 {
            for x in 0..4 {
                varied[row * 64 + x] = 129;
                assert!(!search.is_uniform((&varied, 64), (0, 0), true));
                varied[row * 64 + x] = 128;
            }
        }
        assert_eq!(
            search.search(
                (&flat, 64),
                (16, 8, 8, 8),
                &|mv| mv == [-8 * 8, 0],
                false,
                None
            ),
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
            search.search((&binary, 64), (32, 16, 8, 8), &|_| true, false, None),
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
            search.search((&img, 64), (40, 24, 16, 16), &|_| true, false, None),
            Some(([-20 * 8, -32 * 8], 0))
        );
        assert_eq!(
            search.search((&img, 64), (28, 32, 4, 8), &|_| true, true, None),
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
            search.search((&img, 96), (64, 64, 32, 32), &|_| true, false, None),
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
                search.search(
                    (&img, 128),
                    (96, 0, 8, 8),
                    &|_| true,
                    false,
                    Some((&refs, lambda, 4))
                ),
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
        let found = search.search(
            (&img, 96),
            (64, 0, 16, 8),
            &|_| true,
            false,
            Some((&refs, lambda, 4)),
        );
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
        let found = search.search(
            (&img, 96),
            (64, 0, 16, 8),
            &|_| true,
            false,
            Some((&refs, lambda, 4)),
        );
        assert_eq!(found, Some(([0, -64 * 8], 0)));
    }

    fn dc_shifted_img(delta: u16, decoy: bool) -> Vec<u16> {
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
                img[r * 96 + 48 + c] = pat + delta;
                if decoy {
                    img[r * 96 + 24 + c] = if r < 8 && c < 8 { pat + delta } else { 200 };
                }
            }
        }
        img
    }

    #[test]
    fn search_rd_grad_fallback_finds_dc_shifted_copy() {
        let img = dc_shifted_img(10, false);
        let search = BvSearch::new(&img, 96, (96, 32), 64);
        let lambda = Lambda::from_qindex(140, BitDepth::Eight).unwrap();
        let found = search.search(
            (&img, 96),
            (48, 0, 16, 16),
            &|mv| mv[1] <= -16 * 8,
            false,
            Some((&[], lambda, 4)),
        );
        assert_eq!(found, Some(([0, -48 * 8], 256 * 10 * 10)));
    }

    #[test]
    fn search_morph_finds_dc_shifted_copy_with_zero_dc_sse() {
        let img = dc_shifted_img(36, true);
        let search = BvSearch::new(&img, 96, (96, 32), 64);
        let lambda = Lambda::from_qindex(140, BitDepth::Eight).unwrap();
        let found = search.search_morph(
            (&img, 96),
            (48, 0, 16, 16),
            &|mv| mv[1] <= -16 * 8,
            false,
            4,
            Some((&[], lambda)),
        );
        assert_eq!(found, Some(([0, -48 * 8], 0)));
    }

    fn morph_subpel_packet(bit_depth: BitDepth, threads: usize) -> Vec<u8> {
        use crate::{Config, Encoder, PixelFormat, Preset, RateControlMode, SourceFrame};
        let (width, height, scale) = (128usize, 128usize, bit_depth.max_sample() / 255);
        let mut luma = vec![28 * scale; width * height];
        for row in 0..32 {
            for col in 0..32 {
                let pat = (30 + ((row * 17 + col * 31 + (row ^ col) * 9) % 140)) as u16 * scale;
                luma[(8 + row) * width + 8 + col] = pat;
                luma[(8 + row) * width + 72 + col] = pat + 36 * scale;
            }
            for col in 0..31 {
                let left = luma[(8 + row) * width + 8 + col];
                let right = luma[(8 + row) * width + 8 + col + 1];
                luma[(72 + row) * width + 72 + col] = u16::midpoint(left, right);
            }
            luma[(72 + row) * width + 72 + 31] = luma[(8 + row) * width + 8 + 31];
        }
        let uv = vec![128 * scale; (width / 2) * (height / 2)];
        let mut config = Config::new(width as u32, height as u32);
        config.bit_depth = bit_depth;
        config.chroma = PixelFormat::Yuv420;
        config.preset = Preset::new(6).unwrap();
        config.threads = threads.into();
        config.rate_control = RateControlMode::ConstantQp { qp: 80 };
        config.content_class = crate::ContentClass::Natural;
        let spec = "palette=1,intrabc=1,intrabc_local=1,intrabc_drl=2,intrabc_small=1,intrabc_morph=1,intrabc_subpel=1,bawp=1";
        config.preset_overrides = spec
            .split(',')
            .filter_map(|kv| kv.split_once('='))
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        let frame = SourceFrame::new(&config, 0, [luma, uv.clone(), uv]).unwrap();
        let mut enc = Encoder::new(config).unwrap();
        enc.send_frame(frame).unwrap();
        enc.flush().unwrap();
        enc.receive_packet().unwrap().unwrap().data
    }

    #[test]
    fn morph_grad_and_subpel_intrabc_round_trip() {
        for bd in [BitDepth::Eight, BitDepth::Ten] {
            let one = morph_subpel_packet(bd, 1);
            assert_eq!(one, morph_subpel_packet(bd, 2), "{bd:?} thread determinism");
            let dec = crate::test_support::decode(&one);
            let bps = if bd == BitDepth::Eight { 1 } else { 2 };
            assert_eq!(dec.len(), 128 * 128 * 3 / 2 * bps, "{bd:?}");
        }
    }

    #[test]
    #[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
    fn avm_decodes_morph_grad_and_subpel_intrabc_like_splot() {
        let avmdec = crate::test_support::required_avm_decoder();
        for bd in [BitDepth::Eight, BitDepth::Ten] {
            let units = morph_subpel_packet(bd, 1);
            let splot = crate::test_support::decode(&units);
            let avm =
                crate::test_support::avm_decode(&avmdec, &[units], (128, 128), bd, "ibc-morph");
            crate::test_support::assert_same_samples(&avm, &splot, "intrabc-morph-subpel");
        }
    }
}
