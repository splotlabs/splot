// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Temporal filtering of key frames and hidden [`FrameKind::Base`] frames
//! before they are coded.
//!
//! A key frame takes up to the preset's key-frame `tf_frames` later
//! neighbours and a base frame up to its base-frame `tf_frames` neighbours
//! on each side, nearest first, among the frames `sources` gives (the
//! encoder gives the lookahead window before the next planned key frame).
//! The motion of the frame against each neighbour is the lookahead's
//! open-loop motion: the kept search of the pair, else a new one.
//!
//! The filtered block `f` minimizes what the source `x` and the neighbours
//! `n` lose by it. The bits of a neighbour that predicts from `f` with the
//! mean squared error `e` grow with `ln(e + D)`, so one unit of error costs
//! it `D / (e + D)` of the distortion unit that it costs the frame itself,
//! with `D` the noise of its quantizer. The minimum is the mean of `x` with
//! weight 1 and each `n` with that share. A block with a larger error also
//! predicts from `f` less often, so the weight is the square of the share.
//! `D` is the quantization noise at the base qindex over [`NOISE_DIVISOR`],
//! as the frame that refers to `f` also refers to others. The preset's
//! `tf_strength` scales the weights.
//!
//! Each 16x16 luma quadrant of a 64x64 block has its own vector and weight.
//! It takes the 16x16 vector when the four 16x16 SADs sum to at most
//! [`SPLIT_EIGHTHS`] eighths of the 32x32 SAD, else the 32x32 vector, and
//! moves it by the eighths of a sample where a parabola through the errors
//! of the neighbouring whole samples has its minimum, if that lowers the
//! error: a mean of misaligned frames would blur the frame. Chroma takes the
//! vector and the lower of the luma weight and that of its own error.
//!
//! Coding uses the filtered frame. Statistics still use the source.
//! Arithmetic is integer and per block, so the result does not depend on the
//! thread count.

use std::sync::Arc;

use fearless_simd::Simd;
use splot_core::simd::SimdBackend;
use splot_parallel::WorkerPool;
use splot_recon::{
    BitDepth, InterpolationFilter, PlaneSlice, ReconSample, SubpelPredictParams,
    subpel_predict_block_strided_into_with,
};

use crate::frame::{PlaneStorage, SourceFrame, SourcePlanes};
use crate::gop::GopFrame;
use crate::hme::{FrameMotion, SB};
use crate::kernels::motion::Motion;
use crate::kernels::temporal_filter::{MAX_WEIGHT, accumulate, initialize, normalize};
use crate::kernels::{BlockDims, sse_block};
use crate::lookahead::{Lookahead, Sources};
use crate::preset::FrameKind;

/// The side of a weight quadrant in luma samples.
const QUAD: usize = 16;
/// Quadrants per block side.
const GRID: usize = SB / QUAD;
/// Quadrants of a block.
const QUADRANTS: usize = GRID * GRID;
/// A 32x32 block takes its 16x16 vectors when their SADs sum to at most this
/// many eighths of its own SAD.
const SPLIT_EIGHTHS: u64 = 7;
/// The divisor of the quantization noise; see the module documentation.
const NOISE_DIVISOR: u32 = 4;

/// One neighbour of the centre frame and the motion of the centre against it.
struct Neighbour<'a> {
    frame: &'a SourceFrame,
    motion: Arc<FrameMotion>,
}

/// The weights of the neighbours of a frame.
#[derive(Clone, Copy)]
struct Weighting {
    /// `D` of the module documentation, in 1/16 at 8 bits; at least 1.
    noise: u32,
    /// The weight of a prediction equal to the frame.
    full: u32,
    bit_depth: BitDepth,
}

impl Weighting {
    /// The weight of a prediction of `samples` samples with the squared
    /// error `sse`.
    fn of(self, sse: u64, samples: usize) -> u32 {
        let sse = sse >> (2 * (self.bit_depth.bits() - 8));
        let (error, noise) = (sse * 16 / samples as u64, u64::from(self.noise));
        let share = noise * u64::from(MAX_WEIGHT) / (error + noise);
        ((share * share * u64::from(self.full)) / u64::from(MAX_WEIGHT * MAX_WEIGHT)) as u32
    }
}

/// The filtered frame of `plan` from the frames `sources` holds, with the
/// `(neighbours per side, strength percent)` of `settings`
/// (`[key frames, base frames]`); `None` when the frame is not filtered.
/// `noise` is the [`crate::tpl::quantization_noise`] of the base qindex and
/// `subsampling` the chroma subsampling `[x, y]`.
pub(crate) fn filter_frame(
    lookahead: &Lookahead,
    sources: Sources<'_>,
    plan: &GopFrame,
    noise: u32,
    settings: [(u8, u8); 2],
    subsampling: [u8; 2],
    pool: Option<&WorkerPool>,
) -> Option<SourceFrame> {
    let key = plan.is_intra();
    let (frames, strength) = settings[usize::from(!key)];
    let kind = FrameKind::of(key, plan.layer, plan.refresh_frame_flags);
    let hidden_base = !plan.show_frame && kind == FrameKind::Base;
    if frames == 0 || strength == 0 || !(key || hidden_base) {
        return None;
    }
    let display = plan.display_index;
    let centre = sources(display)?;
    let neighbour = |other: u64| {
        Some(Neighbour {
            frame: sources(other)?,
            motion: lookahead.pair_motion((display, other))?,
        })
    };
    let mut open = [true, !key];
    let mut neighbours = Vec::new();
    for distance in 1..=u64::from(frames) {
        for (side, open) in open.iter_mut().enumerate() {
            let other = match side {
                0 => display.checked_add(distance),
                _ => display.checked_sub(distance),
            };
            let other = other.filter(|other| *open && plan.scene.contains(other));
            match other.and_then(neighbour) {
                Some(found) => neighbours.push(found),
                None => *open = false,
            }
        }
    }
    if neighbours.is_empty() {
        return None;
    }
    let weighting = Weighting {
        noise: (noise / NOISE_DIVISOR).max(1),
        full: MAX_WEIGHT * u32::from(strength) / 100,
        bit_depth: centre.bit_depth(),
    };
    let planes = match centre.planes() {
        SourcePlanes::Eight(planes) => {
            let views = centre.views(planes);
            PlaneStorage::Eight(filter(
                lookahead.backend,
                views,
                &neighbours,
                weighting,
                subsampling,
                pool,
            )?)
        }
        SourcePlanes::Ten(planes) => {
            let views = centre.views(planes);
            PlaneStorage::Ten(filter(
                lookahead.backend,
                views,
                &neighbours,
                weighting,
                subsampling,
                pool,
            )?)
        }
    };
    Some(centre.with_planes(centre.plane_sizes(), planes))
}

/// The planes that a frame has.
type Views<'a, T> = [Option<PlaneSlice<'a, T>>; 3];

/// The filtered planes of `centre`; `None` if a neighbour has another sample
/// type.
fn filter<T: ReconSample>(
    backend: Option<SimdBackend>,
    centre: Views<'_, T>,
    neighbours: &[Neighbour<'_>],
    weighting: Weighting,
    subsampling: [u8; 2],
    pool: Option<&WorkerPool>,
) -> Option<[Vec<T>; 3]> {
    let neighbours: Vec<(Views<'_, T>, &FrameMotion)> = neighbours
        .iter()
        .map(|n| Some((n.frame.views(n.frame.planes_of()?), &*n.motion)))
        .collect::<Option<_>>()?;
    let height = centre[0]?.height();
    let mut planes: [Vec<T>; 3] = centre.map(|view| {
        view.map_or(Vec::new(), |plane| {
            vec![T::default(); plane.width() * plane.height()]
        })
    });
    let mut rests: [&mut [T]; 3] = planes.each_mut().map(Vec::as_mut_slice);
    let mut strips = Vec::new();
    for by in 0..height.div_ceil(SB) {
        let strip: [&mut [T]; 3] = core::array::from_fn(|p| {
            let rest = core::mem::take(&mut rests[p]);
            let Some(plane) = centre[p] else {
                return rest;
            };
            let sy = if p == 0 { 0 } else { subsampling[1] };
            let rows = (((by + 1) * SB) >> sy).min(plane.height()) - ((by * SB) >> sy);
            let (strip, after) = rest.split_at_mut(rows * plane.width());
            rests[p] = after;
            strip
        });
        strips.push((by, strip));
    }
    crate::kernels::encode_simd!(backend, simd => {
        let row = |(by, mut out): (usize, [&mut [T]; 3])| {
            splot_core::in_scope!(simd, filter_row(
                (simd, backend), centre, &neighbours, weighting, subsampling, by, &mut out,
            ));
        };
        match pool {
            Some(pool) => drop(pool.map(strips, row)),
            None => strips.into_iter().for_each(row),
        }
    });
    Some(planes)
}

/// Writes the filtered rows of block row `by` of each plane into `out`.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn filter_row<S: Simd, T: ReconSample>(
    (simd, backend): (S, Option<SimdBackend>),
    centre: Views<'_, T>,
    neighbours: &[(Views<'_, T>, &FrameMotion)],
    weighting: Weighting,
    subsampling: [u8; 2],
    by: usize,
    out: &mut [&mut [T]; 3],
) {
    let cols = centre[0].map_or(0, |luma| luma.width().div_ceil(SB));
    let mut own = vec![T::default(); SB * SB];
    let mut accum = vec![0u32; SB * SB];
    let mut pred = [T::default(); QUAD * QUAD];
    let mut found = vec![[None; QUADRANTS]; neighbours.len()];
    for bx in 0..cols {
        for (p, plane) in centre.into_iter().flatten().enumerate() {
            let subsampling = if p == 0 { [0, 0] } else { subsampling };
            let [sx, sy] = subsampling;
            let (bw, bh, qw, qh) = (SB >> sx, SB >> sy, QUAD >> sx, QUAD >> sy);
            let (x0, y0) = ((bx * SB) >> sx, (by * SB) >> sy);
            let (own, stride) = rows_at(plane, [x0 as i32, y0 as i32], (bw, bh), &mut own);
            for (accum, own) in accum.chunks_exact_mut(bw).zip(own.chunks(stride)).take(bh) {
                initialize(simd, &own[..bw], accum);
            }
            let mut counts = [MAX_WEIGHT; QUADRANTS];
            for ((planes, field), found) in neighbours.iter().zip(&mut found) {
                let Some(reference) = planes[p] else {
                    continue;
                };
                let whole = (p == 0).then(|| quadrant_vectors(field, (bx, by)));
                for (q, found) in found.iter_mut().enumerate() {
                    let (qx, qy) = (q % GRID * qw, q / GRID * qh);
                    if x0 + qx >= plane.width() || y0 + qy >= plane.height() {
                        continue;
                    }
                    let start = qy * bw + qx;
                    let block = Block {
                        simd,
                        backend,
                        own: &own[qy * stride + qx..],
                        stride,
                        at: [(x0 + qx) as i32, (y0 + qy) as i32],
                        size: (qw, qh),
                        reference,
                        subsampling,
                        bit_depth: weighting.bit_depth,
                    };
                    let weight = if let Some(whole) = &whole {
                        *found = whole[q].map(|mv| {
                            let (mv, sse) = block.align(mv, &mut pred);
                            (mv, weighting.of(sse, qw * qh))
                        });
                        found.map_or(0, |(_, weight)| weight)
                    } else if let Some((mv, luma)) = found.filter(|&(_, weight)| weight > 0) {
                        let sse = block.predict(mv, &mut pred);
                        sse.map_or(0, |sse| weighting.of(sse, qw * qh).min(luma))
                    } else {
                        0
                    };
                    if weight == 0 {
                        continue;
                    }
                    counts[q] += weight;
                    let rows = accum[start..].chunks_mut(bw).zip(pred.chunks_exact(qw));
                    for (accum, pred) in rows.take(qh) {
                        accumulate(simd, pred, weight, &mut accum[..qw]);
                    }
                }
            }
            let width = plane.width();
            for (row, line) in out[p].chunks_exact_mut(width).enumerate() {
                for (q, &count) in counts.iter().enumerate().skip(row / qh * GRID).take(GRID) {
                    let x = x0 + q % GRID * qw;
                    if x >= width {
                        break;
                    }
                    let len = qw.min(width - x);
                    let dst = &mut line[x..x + len];
                    let offset = q % GRID * qw;
                    if count == MAX_WEIGHT {
                        let i = row * stride + offset;
                        dst.copy_from_slice(&own[i..i + len]);
                    } else {
                        let i = row * bw + offset;
                        normalize(simd, &accum[i..i + len], count, dst);
                    }
                }
            }
        }
    }
}

/// The whole-sample vector of each 16x16 quadrant of block `(bx, by)` in
/// `motion`; `None` where the search found none.
fn quadrant_vectors(
    motion: &FrameMotion,
    (bx, by): (usize, usize),
) -> [Option<[i16; 2]>; QUADRANTS] {
    let ((cols16, small), (cols32, large)) = (motion.blocks(1), motion.blocks(2));
    let mut out = [None; QUADRANTS];
    for half in 0..4 {
        let (hx, hy) = (half % 2, half / 2);
        let big = large[(by * 2 + hy) * cols32 + bx * 2 + hx];
        let quads: [usize; 4] = core::array::from_fn(|i| (2 * hy + i / 2) * GRID + 2 * hx + i % 2);
        let parts = quads.map(|q| small[(by * GRID + q / GRID) * cols16 + bx * GRID + q % GRID]);
        let sum: u64 = parts.iter().map(|m| u64::from(m.sad)).sum();
        let split = sum * 8 <= u64::from(big.sad) * SPLIT_EIGHTHS;
        for (q, part) in quads.into_iter().zip(parts) {
            let chosen = if split { part } else { big };
            out[q] = (chosen.sad != Motion::NONE.sad).then_some(chosen.mv);
        }
    }
    out
}

/// A quadrant of a plane of the frame and the plane it predicts from.
struct Block<'a, S: Simd, T: ReconSample> {
    simd: S,
    backend: Option<SimdBackend>,
    /// The samples of the frame from the quadrant on, in rows of `stride`.
    own: &'a [T],
    stride: usize,
    at: [i32; 2],
    size: (usize, usize),
    reference: PlaneSlice<'a, T>,
    subsampling: [u8; 2],
    bit_depth: BitDepth,
}

impl<S: Simd, T: ReconSample> Block<'_, S, T> {
    /// The squared error of the prediction `pred` in rows of `stride`.
    fn sse(&self, pred: &[T], stride: usize) -> u64 {
        let dims = BlockDims::new(self.size.0, self.size.1).unwrap_or(BlockDims::SQUARE_8);
        splot_core::in_scope!(
            self.simd,
            sse_block(self.simd, (self.own, self.stride), (pred, stride), dims)
        )
    }

    /// Writes the prediction at `mv`, in eighths of a luma sample, to `out`
    /// and returns its squared error; `None` if the predictor refuses it.
    fn predict(&self, mv: [i32; 2], out: &mut [T]) -> Option<u64> {
        let (w, h) = self.size;
        let [start_x, start_y] =
            [0, 1].map(|i| (self.at[i] << 10) + ((mv[i] << 7) >> self.subsampling[i]));
        let params = SubpelPredictParams {
            interp: InterpolationFilter::EightTapSharp,
            w,
            h,
            start_x,
            start_y,
            step_x: 1 << 10,
            step_y: 1 << 10,
            first_x: 0,
            first_y: 0,
            last_x: self.reference.width() as i32 - 1,
            last_y: self.reference.height() as i32 - 1,
            bit_depth: self.bit_depth,
        };
        subpel_predict_block_strided_into_with(self.backend?, &self.reference, &params, out, w)
            .ok()?;
        Some(self.sse(out, w))
    }

    /// Writes the prediction of a luma quadrant near the whole-sample vector
    /// `mv` to `out`; returns its vector in eighths of a sample and its
    /// squared error.
    fn align(&self, mv: [i16; 2], out: &mut [T; QUAD * QUAD]) -> ([i32; 2], u64) {
        const AREA: usize = QUAD + 2;
        let mut area = [T::default(); AREA * AREA];
        let from = [0, 1].map(|i| self.at[i] + i32::from(mv[i]) - 1);
        let (area, stride) = rows_at(self.reference, from, (AREA, AREA), &mut area);
        let error = |x: usize, y: usize| self.sse(&area[y * stride + x..], stride);
        let whole = error(1, 1);
        let mv = mv.map(|v| 8 * i32::from(v));
        if whole > 0 {
            let offset = [
                vertex(error(0, 1), whole, error(2, 1)),
                vertex(error(1, 0), whole, error(1, 2)),
            ];
            let mv = [mv[0] + offset[0], mv[1] + offset[1]];
            if offset != [0, 0]
                && let Some(sse) = self.predict(mv, out).filter(|&sse| sse < whole)
            {
                return (mv, sse);
            }
        }
        for (out, row) in out
            .chunks_exact_mut(QUAD)
            .zip(area[stride..].chunks(stride))
        {
            out.copy_from_slice(&row[1..=QUAD]);
        }
        (mv, whole)
    }
}

/// Where the parabola through the errors one sample `before`, `at` and one
/// sample `after` a position has its minimum, in eighths of a sample within
/// a sample; 0 if it has none.
fn vertex(before: u64, at: u64, after: u64) -> i32 {
    let [before, at, after] = [before, at, after].map(|error| error as i64);
    let curve = before + after - 2 * at;
    if curve <= 0 {
        return 0;
    }
    (8 * (before - after) + curve)
        .div_euclid(2 * curve)
        .clamp(-7, 7) as i32
}

/// The `w x h` block of `plane` at `at` and its stride. A block that leaves the
/// plane is a copy in `copy`, with the edge samples of the plane replicated.
fn rows_at<'a, T: ReconSample>(
    plane: PlaneSlice<'a, T>,
    [x, y]: [i32; 2],
    (w, h): (usize, usize),
    copy: &'a mut [T],
) -> (&'a [T], usize) {
    let (width, height) = (plane.width(), plane.height());
    if let (Ok(x), Ok(y)) = (usize::try_from(x), usize::try_from(y))
        && x + w <= width
        && y + h <= height
    {
        let stride = plane.stride_samples();
        return (&plane.samples()[y * stride + x..], stride);
    }
    let before = (-x).clamp(0, w as i32) as usize;
    let after = (width as i32 - x).clamp(before as i32, w as i32) as usize;
    let from = x.clamp(0, width as i32) as usize;
    for (row, out) in copy.chunks_exact_mut(w).take(h).enumerate() {
        let line = plane.row((y + row as i32).max(0) as usize);
        out[..before].fill(line[0]);
        out[before..after].copy_from_slice(&line[from..from + after - before]);
        out[after..].fill(line[width - 1]);
    }
    (copy, w)
}

#[cfg(test)]
#[path = "temporal_filter_tests.rs"]
mod tests;
