// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Intra block copy search: a table of the 8x8 block hashes of the luma
//! source finds earlier copies of a leaf, and a +-4 sample search refines
//! the closest one.

use crate::encoder_syntax::{
    EncoderSyntaxError, IntraTileSyntax, IntrabcModes, IntrabcVectors, LeafBlock, MotionVector,
};

use crate::intra_frame::SourceResidualCoder;
use crate::kernels::{BlockDims, kernels};
use crate::rd::coeff_rate::RateSink;
use crate::rd::{Bits, Lambda, RdCost};
use crate::tile_writer::{LeafChoice, Result};
use splot_recon::{
    BitDepth, InterpolationFilter, PlaneSlice, SubpelPredictParams, subpel_predict_block_into_with,
};

/// The side of the hashed blocks.
const SIDE: usize = 8;
/// The most accepted earlier positions with the leaf's hash that are priced.
const MAX_CANDIDATES: usize = 32;
/// The most earlier positions with the leaf's hash that are looked at; the
/// closest ones are often within the IntraBC delay.
const MAX_SCAN: usize = 1024;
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

/// The 8x8 block hashes of one luma plane, linked to earlier equal-hash positions.
pub(crate) struct BvSearch {
    /// Positions per row of `prev`: `width - 7`.
    columns: usize,
    rows: usize,
    /// Previous earlier raster position with the same 8x8 hash, or `u32::MAX`.
    prev: Vec<u32>,
}

impl BvSearch {
    /// The hashes of every 8x8 block of the `width x height` plane `luma`
    /// with stride `stride`.
    pub(crate) fn new(luma: &[u16], stride: usize, (width, height): (usize, usize)) -> Self {
        let columns = (width + 1).saturating_sub(SIDE);
        let rows = (height + 1).saturating_sub(SIDE);
        let mut hashes = vec![0u32; columns * rows];
        if !hashes.is_empty() {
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
                        &mut hashes[top * columns..][..columns],
                    );
                }
            }
        }
        let mut prev = vec![u32::MAX; hashes.len()];
        if !hashes.is_empty() {
            let cap = (hashes.len() * 2).next_power_of_two().max(16);
            let mut heads = vec![(0u32, u32::MAX); cap];
            for (at, &hash) in hashes.iter().enumerate() {
                if let Some(last) = insert_head(&mut heads, hash, at as u32) {
                    prev[at] = last;
                }
            }
        }
        Self {
            columns,
            rows,
            prev,
        }
    }

    /// The whole-sample block vector `[row, col]` in 1/8 samples, and its
    /// squared error, of the copy of the `w x h` luma block at `(x, y)` with
    /// the lowest squared error over `luma` (stride `stride`) among: the
    /// [`MAX_CANDIDATES`] closest earlier blocks (of the [`MAX_SCAN`]
    /// closest) whose top-left 8x8 hash matches and that `valid` accepts, then every vector within
    /// [`REFINE`] samples of the best of them that `valid` accepts. A tie
    /// keeps the earlier candidate. `None` without an accepted candidate.
    /// A block under 8 samples on a side is searched only with `small`,
    /// through the hash of the 8x8 block that holds its top-left sample.
    pub(crate) fn search(
        &self,
        (luma, stride): (&[u16], usize),
        (x, y, w, h): (usize, usize, usize, usize),
        valid: impl Fn([i32; 2]) -> bool,
        small: bool,
    ) -> Option<([i32; 2], u64)> {
        let (ax, ay) = if w < SIDE || h < SIDE {
            if !small {
                return None;
            }
            (x & !(SIDE - 1), y & !(SIDE - 1))
        } else {
            (x, y)
        };
        if ax >= self.columns || ay >= self.rows {
            return None;
        }
        let cost = |dy: i64, dx: i64| copy_cost((luma, stride), (x, y, w, h), &valid, (dy, dx));
        let here = ay * self.columns + ax;
        let mut cur = *self.prev.get(here)?;
        let mut best: Option<([i32; 2], u64)> = None;
        let mut priced = 0;
        let mut scanned = 0;
        while cur != u32::MAX && scanned < MAX_SCAN {
            let at = cur;
            cur = self.prev[at as usize];
            scanned += 1;
            let (sy, sx) = (
                (at as usize / self.columns) as i64,
                (at as usize % self.columns) as i64,
            );
            let Some(found) = cost(sy - ay as i64, sx - ax as i64) else {
                continue;
            };
            if found.1 == 0 {
                return Some(found);
            }
            if best.is_none_or(|(_, sse)| found.1 < sse) {
                best = Some(found);
            }
            priced += 1;
            if priced == MAX_CANDIDATES {
                break;
            }
        }
        Some(refine(best?, cost))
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

/// `best` or the lowest-cost vector within [`REFINE`] samples of it.
fn refine(
    mut best: ([i32; 2], u64),
    cost: impl Fn(i64, i64) -> Option<([i32; 2], u64)>,
) -> ([i32; 2], u64) {
    let (row, col) = (i64::from(best.0[0] / 8), i64::from(best.0[1] / 8));
    for dy in -REFINE..=REFINE {
        for dx in -REFINE..=REFINE {
            if (dy, dx) == (0, 0) {
                continue;
            }
            if let Some(found) = cost(row + dy, col + dx)
                && found.1 < best.1
            {
                best = found;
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
) -> Result<Option<Bits>> {
    let mut sink = RateSink::frozen();
    match syntax.write_intrabc_modes(
        leaf,
        IntrabcModes {
            bv,
            drl,
            morph: false,
        },
        &mut sink,
    ) {
        Ok(()) => Ok(Some(sink.bits)),
        Err(EncoderSyntaxError::Unsupported(_)) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// The `(drl, bits)` in `0..ref_count` that minimizes [`intrabc_bv_rate`]
/// for `bv` at `leaf`; ties keep the lower `drl`.
#[cold]
#[inline(never)]
pub(crate) fn best_drl_by_rate(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    bv: MotionVector,
    ref_count: usize,
) -> Result<Option<(usize, Bits)>> {
    let mut best: Option<(usize, Bits)> = None;
    for drl in 0..ref_count {
        if let Some(bits) = intrabc_bv_rate(syntax, leaf, bv, drl)?
            && best.is_none_or(|(_, best_bits)| bits < best_bits)
        {
            best = Some((drl, bits));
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

/// Rate-aware IntraBC candidates when `seq_max_bvp_drl_bits_minus_1 > 0`:
/// selects the `RefMvIdx` of the hash-search vector by exact `intrabc_mode`,
/// DRL index and BVD syntax rate ([`best_drl_by_rate`]), and also evaluates
/// every valid reference vector in the BVP DRL stack as a zero-BVD candidate
/// so zero-BVD hits at `drl > 0` are not missed.
#[cold]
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
    let refs = syntax.intrabc_ref_bvs(leaf)?;
    let mut hash_cand: Option<(MotionVector, usize)> = None;
    if let Some(mut best) = search.search((luma, stride), rect, valid, small) {
        if subpel && best.1 != 0 {
            best = refine_quarter(plane, rect, valid, best, predicted);
        }
        let ([row, col], _) = best;
        #[cfg(test)]
        let [row, col] = quarter_moved([row, col], valid);
        let bv = MotionVector { row, col };
        if let Some((drl, _)) = best_drl_by_rate(syntax, leaf, bv, refs.len())? {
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
        let Some((drl, rate)) = best_drl_by_rate(syntax, leaf, bv, refs.len())? else {
            continue;
        };
        let j = RdCost {
            distortion: sse,
            rate,
        }
        .cost(lambda);
        if best_ref.is_none_or(|(best_j, ..)| j < best_j) {
            best_ref = Some((j, bv, drl));
        }
    }
    if let Some(cand) = hash_cand {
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
    let refs = syntax.intrabc_ref_bvs(leaf)?;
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
        let search = BvSearch::new(&plane, 11, (8, 17));
        let found = search.search((&plane, 11), (0, 9, 8, 8), |_| true, false);
        assert_eq!(found, Some(([-9 * 8, 0], 0)));
    }

    #[test]
    fn finds_the_exact_earlier_copy() {
        let plane = plane();
        let search = BvSearch::new(&plane, 64, (64, 32));
        let found = search.search((&plane, 64), (40, 20, 16, 8), |_| true, false);
        assert_eq!(found, Some(([-16 * 8, -32 * 8], 0)));
    }

    #[test]
    fn keeps_the_first_of_two_exact_copies() {
        let mut plane = plane();
        plane[(12 + 7) * 64 + 24 + 15] = plane[(4 + 7) * 64 + 8 + 15];
        let search = BvSearch::new(&plane, 64, (64, 32));
        let found = search.search((&plane, 64), (40, 20, 16, 8), |_| true, false);
        assert_eq!(found, Some(([-8 * 8, -16 * 8], 0)));
    }

    /// Without the exact copy, the hash of the top-left 8x8 still finds the
    /// near copy, whose squared error is the one changed sample.
    #[test]
    fn falls_back_to_valid_near_copies() {
        let plane = plane();
        let search = BvSearch::new(&plane, 64, (64, 32));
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
        let search = BvSearch::new(&flat, 64, (64, 32));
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
        let search = BvSearch::new(&binary, 64, (64, 32));
        assert_eq!(
            search.search((&binary, 64), (32, 16, 8, 8), |_| true, false),
            Some(([-12 * 8, -24 * 8], 0))
        );
    }
}
