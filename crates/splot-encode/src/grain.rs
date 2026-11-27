// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Film grain estimation: the § 5.18.10.2 model of the noise of a key frame
//! source, which § 7.21.7 synthesizes at the decoder.
//!
//! The noise of a block is the residual of its least-squares plane. A block
//! is flat when its residual deviation is at most [`FLAT_DEVIATIONS`]
//! sampling deviations above the lower quartile of its intensity cell, which
//! a pure-noise block meets with a probability of about 98%. The flat blocks
//! give the noise deviation of each intensity, the autoregressive filter
//! ([`ar`]) and the chroma scaling index; a § 7.21.7 synthesis on a flat
//! frame converts each deviation into a scaling.

use splot_core::headers::film_grain::{FilmGrainModel, FilmGrainScalingPoint};
use splot_core::headers::frame::MAX_FILM_GRAIN_POINTS;
use splot_recon::PixelFormat;

use crate::error::Result;
use crate::frame::SourceFrame;

#[path = "grain_ar.rs"]
mod ar;

/// Luma side of a noise block; a chroma block is its co-located area.
const BLOCK: usize = 16;
/// Intensity bins of each scaling function, over the 8-bit sample range.
const BINS: usize = 16;
/// Blocks a cell needs for a flatness limit of its own.
const MIN_BLOCKS: usize = 8;
/// The noise standard deviation, in 8-bit samples, below which a plane gets
/// no grain.
const MIN_SIGMA: f64 = 1.0;
/// Sampling deviations of a block's noise estimate above the lower quartile
/// of its cell up to which a block is flat; the quartile itself lies 0.674
/// deviations under the median.
const FLAT_DEVIATIONS: f64 = 2.0 + 0.674;
/// Normal quantiles of the lower decile and quartile: their distance in a
/// cell measures the sampling deviation from the noise-dominated lower tail.
const DECILE_TO_QUARTILE: f64 = 1.2816 - 0.6745;
/// Fitted variation of the chroma noise over the blocks, as a fraction of
/// its mean, under which the chroma index stays the chroma sample.
const INDEX_VARIATION: f64 = 0.1;
/// Fraction of the variance of the chroma block deviations that the fitted
/// index must explain; block sampling noise alone explains about `2 / n`.
const INDEX_EXPLAINED: f64 = 0.5;
/// Scaling error, in units, that a dropped point may leave, plus the
/// fraction [`POINT_TOLERANCE`] of the point's scaling.
const POINT_UNITS: f64 = 1.0;
/// See [`POINT_UNITS`].
const POINT_TOLERANCE: f64 = 0.03;
/// Extra relative RMS error of the chroma noise that
/// `chroma_scaling_from_luma` may give over the chroma's own function.
const CSFL_TOLERANCE: f64 = 0.05;
/// The variance, in squared samples, of the § 7.21.7.5 rounding of the noise.
const ROUNDING_VARIANCE: f64 = 1.0 / 12.0;
/// `(cb_mult, cb_luma_mult, cb_offset)` that index a chroma scaling by the
/// chroma sample alone (§ 7.21.7.5).
const CHROMA_INDEX: (u8, u8, u16) = (192, 128, 256);

/// The noise of one block of one plane.
#[derive(Clone, Copy)]
struct Block {
    /// Mean sample, on the 8-bit scale.
    mean: f64,
    /// Residual standard deviation, in samples of the frame's bit depth.
    sigma: f64,
    flat: bool,
}

/// The block noise of one plane on the luma block grid.
struct PlaneNoise {
    width: usize,
    /// Block width and height in this plane.
    block: (usize, usize),
    cols: usize,
    blocks: Vec<Block>,
    /// The residual of each sample of a whole block, divided by its block's
    /// `sigma` in flat blocks.
    residual: Vec<f32>,
}

impl PlaneNoise {
    fn flat_at(&self, x: usize, y: usize) -> bool {
        let (col, row) = (x / self.block.0, y / self.block.1);
        col < self.cols
            && self
                .blocks
                .get(row * self.cols + col)
                .is_some_and(|block| block.flat)
    }

    /// The `(intensity, deviation)` of the flat blocks.
    fn flat(&self) -> impl Iterator<Item = (f64, f64)> + '_ {
        self.blocks
            .iter()
            .filter(|block| block.flat)
            .map(|block| (block.mean, block.sigma))
    }
}

/// The film grain model of the noise in `frame` of `chroma`, or `None` when
/// every plane's noise stays under [`MIN_SIGMA`]. 4:2:0 keeps both chroma
/// planes when either is noisy (§ 6.17.10.2); a chroma plane without noise
/// then gets one point of scaling 0, which adds no noise (§ 7.21.7.5).
#[cold]
#[inline(never)]
pub(crate) fn estimate(frame: &SourceFrame, chroma: PixelFormat) -> Result<Option<FilmGrainModel>> {
    let bit_depth = frame.bit_depth();
    let unit = f64::from(1u32 << (bit_depth.bits() - 8));
    let sizes = frame.plane_sizes();
    let Some(luma) = sizes.first() else {
        return Ok(None);
    };
    let grid = (luma.width() / BLOCK, luma.height() / BLOCK);
    let sub = (
        usize::from(chroma.subsampling_x()),
        usize::from(chroma.subsampling_y()),
    );
    let mut planes: Vec<PlaneNoise> = Vec::with_capacity(3);
    for (plane, (samples, size)) in frame.planes().iter().zip(sizes).enumerate() {
        let (block, luma) = match planes.first() {
            Some(luma) => (
                (BLOCK >> sub.0, BLOCK >> sub.1),
                Some(luma.blocks.as_slice()),
            ),
            None => ((BLOCK, BLOCK), None),
        };
        let noise = plane_noise(samples, size.width(), block, grid, unit, luma);
        debug_assert_eq!(plane, planes.len());
        planes.push(noise);
    }
    let mut noisy = [false; 3];
    for (noisy, plane) in noisy.iter_mut().zip(&planes) {
        *noisy = bin_noise(plane.flat())
            .iter()
            .any(|&(_, sigma)| sigma >= MIN_SIGMA * unit);
    }
    if !noisy.contains(&true) {
        return Ok(None);
    }
    let pad = chroma == PixelFormat::Yuv420 && noisy[1] != noisy[2];
    let fit = ar::fit(&planes, noisy, sub);
    let mut model = model_shape(fit.lag, [noisy[0], noisy[1] || pad, noisy[2] || pad]);
    let gains = ar::calibrate(&mut model, &fit, chroma, bit_depth)?;

    let mut targets: [Vec<(u8, f64)>; 3] = Default::default();
    let mut chroma_blocks: [Vec<(f64, f64, f64)>; 3] = Default::default();
    let mut indices = [CHROMA_INDEX; 3];
    if noisy[0] {
        targets[0] = bin_noise(planes[0].flat());
    }
    for plane in (1..planes.len()).filter(|&plane| noisy[plane]) {
        let blocks: Vec<(f64, f64, f64)> = planes[plane]
            .blocks
            .iter()
            .zip(&planes[0].blocks)
            .filter(|(block, _)| block.flat)
            .map(|(block, luma)| (luma.mean, block.mean, block.sigma))
            .collect();
        indices[plane] = chroma_index(&blocks);
        targets[plane] = bin_noise(
            blocks
                .iter()
                .map(|&(luma, chroma, sigma)| (merged(indices[plane], luma, chroma), sigma)),
        );
        chroma_blocks[plane] = blocks;
    }
    let raw = |sigma: f64, gain: f64| {
        if gain > 0.0 {
            (sigma * sigma - ROUNDING_VARIANCE).max(0.0).sqrt() / gain
        } else {
            0.0
        }
    };
    let largest = targets
        .iter()
        .zip(gains)
        .flat_map(|(targets, gain)| targets.iter().map(move |&(_, sigma)| raw(sigma, gain)))
        .fold(0.0, f64::max);
    let scaling_minus_8 = (0..=3u8)
        .rev()
        .find(|&m| largest * f64::from(1u32 << m) <= 255.0)
        .unwrap_or(0);
    let step = f64::from(1u32 << scaling_minus_8);
    model.grain_scaling_minus_8 = scaling_minus_8;
    for (plane, targets) in targets.iter().enumerate() {
        if targets.is_empty() {
            continue;
        }
        let points = reduce(
            targets
                .iter()
                .map(|&(value, sigma)| (value, raw(sigma, gains[plane]) * step))
                .collect(),
        );
        let (mult, luma_mult, offset) = indices[plane];
        let index = (Some(mult), Some(luma_mult), Some(offset));
        match plane {
            0 => model.point_y = points,
            1 => {
                (
                    model.point_cb,
                    (model.cb_mult, model.cb_luma_mult, model.cb_offset),
                ) = (points, index)
            }
            _ => {
                (
                    model.point_cr,
                    (model.cr_mult, model.cr_luma_mult, model.cr_offset),
                ) = (points, index)
            }
        }
    }
    let unit_gain = gains.map(|gain| gain / step);
    let from_luma = noisy == [true; 3]
        && (1..3).all(|plane| {
            let blocks = &chroma_blocks[plane];
            let own = if plane == 1 {
                &model.point_cb
            } else {
                &model.point_cr
            };
            let luma_error = fit_error(
                blocks.iter().map(|&(luma, _, sigma)| (luma, sigma)),
                &model.point_y,
                unit_gain[plane],
            );
            let own_error = fit_error(
                blocks
                    .iter()
                    .map(|&(luma, chroma, sigma)| (merged(indices[plane], luma, chroma), sigma)),
                own,
                unit_gain[plane],
            );
            luma_error <= own_error + CSFL_TOLERANCE
        });
    if from_luma {
        model.chroma_scaling_from_luma = true;
        (model.point_cb, model.point_cr) = (Vec::new(), Vec::new());
        (model.cb_mult, model.cb_luma_mult, model.cb_offset) = (None, None, None);
        (model.cr_mult, model.cr_luma_mult, model.cr_offset) = (None, None, None);
    }
    for (count, points) in [
        (&mut model.num_y_points, &model.point_y),
        (&mut model.num_cb_points, &model.point_cb),
        (&mut model.num_cr_points, &model.point_cr),
    ] {
        *count = u8::try_from(points.len()).unwrap_or(u8::MAX);
    }
    Ok(Some(model))
}

/// A model of AR lag `lag` with the single point `(128, 0)` in each plane
/// that `points` marks, the default chroma index, and every other field 0,
/// empty or absent.
fn model_shape(lag: u8, points: [bool; 3]) -> FilmGrainModel {
    let point = |on: bool| {
        if on {
            vec![FilmGrainScalingPoint::new(128, 0)]
        } else {
            Vec::new()
        }
    };
    let (mult, luma_mult, offset) = CHROMA_INDEX;
    let index = |on: bool| {
        (
            on.then_some(mult),
            on.then_some(luma_mult),
            on.then_some(offset),
        )
    };
    let mut model = FilmGrainModel::default();
    (model.num_y_points, model.point_y) = (u8::from(points[0]), point(points[0]));
    (model.num_cb_points, model.point_cb) = (u8::from(points[1]), point(points[1]));
    (model.num_cr_points, model.point_cr) = (u8::from(points[2]), point(points[2]));
    model.ar_coeff_lag = lag;
    (model.cb_mult, model.cb_luma_mult, model.cb_offset) = index(points[1]);
    (model.cr_mult, model.cr_luma_mult, model.cr_offset) = index(points[2]);
    model
}

/// The block noise of a plane of row length `width`: each `block` of the
/// `grid` minus its least-squares plane, with the flat blocks marked; a
/// chroma plane passes the `luma` blocks.
fn plane_noise(
    samples: &[u16],
    width: usize,
    block: (usize, usize),
    grid: (usize, usize),
    unit: f64,
    luma: Option<&[Block]>,
) -> PlaneNoise {
    let (block_w, block_h) = block;
    let (cols, rows) = grid;
    let count = (block_w * block_h) as f64;
    let center = |side: usize| (side as f64 - 1.0) / 2.0;
    let (center_x, center_y) = (center(block_w), center(block_h));
    let moment = |side: usize| count * (side * side - 1) as f64 / 12.0;
    let (moment_x, moment_y) = (moment(block_w), moment(block_h));
    let mut residual = vec![0.0f32; samples.len()];
    let mut blocks = Vec::with_capacity(cols * rows);
    for top in (0..rows).map(|row| row * block_h) {
        for left in (0..cols).map(|col| col * block_w) {
            let at = |x: usize, y: usize| f64::from(samples[(top + y) * width + left + x]);
            let (mut sum, mut sum_x, mut sum_y) = (0.0, 0.0, 0.0);
            for y in 0..block_h {
                for x in 0..block_w {
                    let value = at(x, y);
                    sum += value;
                    sum_x += (x as f64 - center_x) * value;
                    sum_y += (y as f64 - center_y) * value;
                }
            }
            let (mean, slope_x, slope_y) = (sum / count, sum_x / moment_x, sum_y / moment_y);
            let mut energy = 0.0;
            for y in 0..block_h {
                for x in 0..block_w {
                    let value = at(x, y)
                        - mean
                        - slope_x * (x as f64 - center_x)
                        - slope_y * (y as f64 - center_y);
                    residual[(top + y) * width + left + x] = value as f32;
                    energy += value * value;
                }
            }
            blocks.push(Block {
                mean: mean / unit,
                sigma: (energy / (count - 3.0)).sqrt(),
                flat: false,
            });
        }
    }
    mark_flat(&mut blocks, count - 3.0, luma);
    for (index, block) in blocks.iter().enumerate() {
        if block.flat && block.sigma > 0.0 {
            let (left, top) = (index % cols * block_w, index / cols * block_h);
            for row in residual[top * width..].chunks_mut(width).take(block_h) {
                for value in &mut row[left..left + block_w] {
                    *value /= block.sigma as f32;
                }
            }
        }
    }
    PlaneNoise {
        width,
        block,
        cols,
        blocks,
        residual,
    }
}

/// Marks the flat blocks of each cell: a cell is an intensity bin, or for
/// chroma a pair of half-resolution chroma and `luma` bins, as chroma noise
/// often follows luma. A cell of fewer than [`MIN_BLOCKS`] blocks takes the
/// limit of the whole plane, which excludes a noisier cell rather than
/// accepting texture. The sampling deviation is
/// the larger of the decile-to-quartile estimate and that of white noise: a
/// residual of `freedom` degrees of freedom has a deviation estimate of
/// relative sampling deviation `1 / sqrt(2 * freedom)`, and correlated noise
/// spreads more.
fn mark_flat(blocks: &mut [Block], freedom: f64, luma: Option<&[Block]>) {
    let white = 1.0 / (2.0 * freedom).sqrt();
    let cell = |index: usize, block: &Block| match luma.and_then(|luma| luma.get(index)) {
        Some(luma) => bin(block.mean) / 2 * (BINS / 2) + bin(luma.mean) / 2,
        None => bin(block.mean),
    };
    let mut cells = vec![Vec::new(); BINS * BINS / 4];
    for (index, block) in blocks.iter().enumerate() {
        cells[cell(index, block)].push(block.sigma);
    }
    let limit = |mut sigmas: Vec<f64>| {
        if sigmas.len() < MIN_BLOCKS {
            return None;
        }
        sigmas.sort_by(f64::total_cmp);
        let (decile, quartile) = (sigmas[sigmas.len() / 10], sigmas[sigmas.len() / 4]);
        let deviation = ((quartile - decile) / DECILE_TO_QUARTILE).max(quartile * white);
        Some(quartile + FLAT_DEVIATIONS * deviation)
    };
    let plane = limit(blocks.iter().map(|block| block.sigma).collect());
    let limits: Vec<Option<f64>> = cells
        .into_iter()
        .map(|sigmas| {
            if sigmas.len() < MIN_BLOCKS {
                plane
            } else {
                limit(sigmas)
            }
        })
        .collect();
    for index in 0..blocks.len() {
        let limit = limits[cell(index, &blocks[index])];
        blocks[index].flat = limit.is_some_and(|limit| blocks[index].sigma <= limit);
    }
}

/// The intensity bin of an index on the 8-bit scale.
fn bin(index: f64) -> usize {
    (index.max(0.0) as usize * BINS / 256).min(BINS - 1)
}

/// The `(point value, RMS deviation)` of each intensity bin of the
/// `(index, deviation)` blocks; the value is the mean index of the bin.
fn bin_noise(blocks: impl Iterator<Item = (f64, f64)>) -> Vec<(u8, f64)> {
    let mut sums = [(0.0, 0.0, 0usize); BINS];
    for (index, sigma) in blocks {
        let sum = &mut sums[bin(index)];
        *sum = (sum.0 + index, sum.1 + sigma * sigma, sum.2 + 1);
    }
    sums.iter()
        .filter(|&&(_, _, count)| count > 0)
        .map(|&(index, energy, count)| {
            let count = count as f64;
            (
                (index / count).clamp(0.0, 255.0) as u8,
                (energy / count).sqrt(),
            )
        })
        .collect()
}

/// The `(cb_mult, cb_luma_mult, cb_offset)` whose § 7.21.7.5 index spans the
/// 8-bit range along the least-squares direction of the chroma deviation of
/// the `(luma, chroma, deviation)` blocks; [`CHROMA_INDEX`] when that
/// direction varies by less than [`INDEX_VARIATION`] of the mean deviation
/// or explains less than [`INDEX_EXPLAINED`] of its variance.
fn chroma_index(blocks: &[(f64, f64, f64)]) -> (u8, u8, u16) {
    let mut normal = vec![0.0; 9];
    let mut rhs = vec![0.0; 3];
    for &(luma, chroma, sigma) in blocks {
        let row = [luma, chroma, 1.0];
        for (i, a) in row.iter().enumerate() {
            rhs[i] += a * sigma;
            for (j, b) in row.iter().enumerate() {
                normal[i * 3 + j] += a * b;
            }
        }
    }
    let Some(slopes) = ar::solve(normal, rhs) else {
        return CHROMA_INDEX;
    };
    let (u, v) = (slopes[0], slopes[1]);
    let span = |values: &mut dyn Iterator<Item = f64>| {
        let (low, high) = values.fold((f64::MAX, f64::MIN), |(low, high), x| {
            (low.min(x), high.max(x))
        });
        high - low
    };
    let mean = blocks.iter().map(|block| block.2).sum::<f64>() / blocks.len().max(1) as f64;
    let luma_span = span(&mut blocks.iter().map(|block| block.0));
    let chroma_span = span(&mut blocks.iter().map(|block| block.1));
    let (mut total, mut unexplained) = (0.0, 0.0);
    for &(luma, chroma, sigma) in blocks {
        let error = sigma - u * luma - v * chroma - slopes[2];
        total += (sigma - mean) * (sigma - mean);
        unexplained += error * error;
    }
    if u.abs() * luma_span + v.abs() * chroma_span < INDEX_VARIATION * mean
        || unexplained > (1.0 - INDEX_EXPLAINED) * total
    {
        return CHROMA_INDEX;
    }
    let z_span = span(
        &mut blocks
            .iter()
            .map(|&(luma, chroma, _)| u * luma + v * chroma),
    );
    let k = (127.0 / 64.0 / u.abs().max(v.abs())).min(255.0 / z_span.max(f64::EPSILON));
    let mult = |slope: f64| (128.0 + (64.0 * k * slope).round()).clamp(0.0, 255.0) as u8;
    let (luma_mult, chroma_mult) = (mult(u), mult(v));
    let start = blocks
        .iter()
        .map(|&(luma, chroma, _)| merged((chroma_mult, luma_mult, 256), luma, chroma))
        .fold(f64::MAX, f64::min);
    let offset = (256.0 - start.floor()).clamp(0.0, 511.0) as u16;
    (chroma_mult, luma_mult, offset)
}

/// The § 7.21.7.5 chroma scaling index, on the 8-bit scale, of a block with
/// the 8-bit means `luma` and `chroma` under `(mult, luma_mult, offset)`;
/// unclipped below 0 so that [`chroma_index`] can place the offset.
fn merged((mult, luma_mult, offset): (u8, u8, u16), luma: f64, chroma: f64) -> f64 {
    let combined = luma * (f64::from(luma_mult) - 128.0) + chroma * (f64::from(mult) - 128.0);
    (combined / 64.0 + f64::from(offset) - 256.0).min(255.0)
}

/// The rounded `(value, scaling)` points of `points` after dropping, one by
/// one, the interior point that linear interpolation of its neighbours
/// predicts best, while it predicts within the point tolerance or more than
/// [`MAX_FILM_GRAIN_POINTS`] points remain.
fn reduce(mut points: Vec<(u8, f64)>) -> Vec<FilmGrainScalingPoint> {
    while points.len() > 2 {
        let Some((index, error)) = (1..points.len() - 1)
            .map(|i| {
                let ((x0, y0), (x, y), (x1, y1)) = (points[i - 1], points[i], points[i + 1]);
                let t = f64::from(x - x0) / f64::from(x1 - x0);
                (i, (y0 + t * (y1 - y0) - y).abs())
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
        else {
            break;
        };
        if points.len() <= MAX_FILM_GRAIN_POINTS
            && error > POINT_UNITS + POINT_TOLERANCE * points[index].1
        {
            break;
        }
        points.remove(index);
    }
    points
        .into_iter()
        .map(|(value, scaling)| {
            FilmGrainScalingPoint::new(value.into(), scaling.round().clamp(0.0, 255.0) as u32)
        })
        .collect()
}

/// The relative RMS error of the deviation that `points` give at a gain of
/// `gain` samples per scaling unit against the `(index, deviation)` blocks.
fn fit_error(
    blocks: impl Iterator<Item = (f64, f64)>,
    points: &[FilmGrainScalingPoint],
    gain: f64,
) -> f64 {
    let (mut sum, mut count) = (0.0, 0usize);
    for (index, sigma) in blocks.filter(|&(_, sigma)| sigma > 0.0) {
        let noise = scaling_at(points, index) * gain;
        let error = ((noise * noise + ROUNDING_VARIANCE).sqrt() - sigma) / sigma;
        sum += error * error;
        count += 1;
    }
    if count == 0 {
        return f64::MAX;
    }
    (sum / count as f64).sqrt()
}

/// The piecewise-linear scaling of `points` at `index`, constant outside
/// the points (§ 7.21.7.4).
fn scaling_at(points: &[FilmGrainScalingPoint], index: f64) -> f64 {
    let point = |p: &FilmGrainScalingPoint| (f64::from(p.value), f64::from(p.scaling));
    let (Some(first), Some(last)) = (points.first(), points.last()) else {
        return 0.0;
    };
    if index <= point(first).0 {
        return point(first).1;
    }
    points
        .windows(2)
        .find(|pair| index < point(&pair[1]).0)
        .map_or(point(last).1, |pair| {
            let ((x0, y0), (x1, y1)) = (point(&pair[0]), point(&pair[1]));
            y0 + (index - x0) / (x1 - x0) * (y1 - y0)
        })
}

#[cfg(test)]
#[path = "grain_tests.rs"]
mod tests;
