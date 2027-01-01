// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! XPSNR, a PSNR whose squared error has a weight for each block of the source.
//!
//! The weight is the reciprocal of the activity of the luma block: the mean
//! output of a high-pass filter plus twice the mean change between frames.
//! The model is that of Helmrich et al., "A Study of the Extended Perceptually
//! Weighted Peak Signal-to-Noise Ratio (XPSNR) for Video Compression with
//! Different Resolutions and Bit Depths", ITU Journal, 2020. The block grid and
//! the borders are those of the `xpsnr` filter of FFmpeg 9.1, with two
//! exceptions: that filter rounds the weighted error of a plane to an integer,
//! and it gives infinity for a video with one exact frame and very small errors.

use splot_core::simd::SimdBackend;
use splot_recon::{BitDepth, PlaneSlice, ReconSample};

use crate::error::{Error, Result};
use crate::frame::{SourceFrame, by_depth};
use crate::kernels::activity::{ActivityFilter, activity_sums};
use crate::kernels::sse_blocks;

const UHD: f64 = 3840.0 * 2160.0;
/// The largest frames with the filter of single samples.
const MAX_FINE_SAMPLES: usize = 2048 * 1152;
/// The largest frames in which a weight has the limit of its neighbours.
const MAX_LIMITED_SAMPLES: usize = 640 * 480;

/// The luma activity of a source frame. It depends on the frame and the ones
/// before it in display order, and not on how they are coded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Activity {
    size: (usize, usize),
    /// The side of a luma block; below 4 the frame is too small for weights.
    block: usize,
    /// The spatial and the temporal sum of each block.
    sums: Vec<[u64; 2]>,
    /// Whether the video has all the past frames that the temporal sums look at.
    /// A missing one counts as black, so the sums then say nothing about motion.
    pub(crate) has_past: bool,
    bit_depth: BitDepth,
}

impl Activity {
    /// The activity of `frame` after `history`: the frame before it and the one
    /// before that. A frame of another format counts as missing, and so does the
    /// one before it.
    pub(crate) fn new(
        backend: Option<SimdBackend>,
        frame: &SourceFrame,
        history: [Option<&SourceFrame>; 2],
        (numerator, denominator): (u32, u32),
    ) -> Result<Self> {
        let size = frame.plane_sizes()[0];
        let size = (size.width(), size.height());
        let samples = size.0 * size.1;
        let block = 4 * (32.0 * (samples as f64 / UHD).sqrt() + 0.5) as usize;
        let filter = ActivityFilter {
            block,
            coarse: samples > MAX_FINE_SAMPLES,
            second_order: numerator / denominator.max(1) >= 32,
        };
        let mut past = history
            .into_iter()
            .take(1 + usize::from(filter.second_order));
        let has_past = past.all(|past| past.is_some_and(|past| same_format(frame, past)));
        let sums = if block < 4 {
            Vec::new()
        } else {
            by_depth!(frame.depth_views(), views => {
                let luma = views[0].ok_or(Error::ReconSizeMismatch)?;
                let [last, older] = history.map(|past| past_luma(frame, past));
                let older = last.and(older);
                activity_sums(backend, luma, [last, older], filter)
            })
        };
        Ok(Self {
            size,
            block,
            sums,
            has_past,
            bit_depth: frame.bit_depth(),
        })
    }

    /// The side of the luma blocks and their weights.
    fn weights(&self) -> (usize, Vec<f64>) {
        let (width, height) = self.size;
        let samples = width * height;
        if self.block < 4 {
            return (width.max(height), vec![1.0]);
        }
        let depth = i32::from(self.bit_depth.bits());
        let ratio = (samples as f64 / UHD).max(1e-5);
        let mean_activity = (16.0 * f64::from(2 * depth - 9).exp2() / ratio.sqrt()).sqrt();
        let least = f64::from(depth - 6).exp2();
        let weights = self.block_weights(|[spatial, temporal], samples, filtered| {
            let activity = if filtered > 0 {
                let spatial = spatial as f64 / f64::from(filtered);
                (spatial + 2.0 * temporal as f64 / f64::from(samples)).max(least)
            } else {
                1.0
            };
            mean_activity / activity
        });
        (self.block, weights)
    }

    /// The `weight` of each block from its spatial and temporal sum, its samples, and
    /// those of them that the spatial filter reaches. In a small frame, the largest
    /// weight of its neighbours limits it. All weights are above zero.
    fn block_weights<W: Copy + Default + PartialOrd>(
        &self,
        weight: impl Fn([u64; 2], u32, u32) -> W,
    ) -> Vec<W> {
        let (width, height) = self.size;
        let coarse = width * height > MAX_FINE_SAMPLES;
        let reach = if coarse { 2 } else { 1 };
        let extent = |start: usize, end: usize| {
            let length = self.block.min(end - start);
            let first = if start == 0 { reach } else { 0 };
            let last = if start + length == end { reach } else { 0 };
            (length as u32, length.saturating_sub(first + last) as u32)
        };
        let columns = width.div_ceil(self.block.max(1));
        let across: Vec<_> = (0..columns)
            .map(|column| extent(column * self.block, width))
            .collect();
        let mut weights = Vec::with_capacity(self.sums.len());
        for (row, sums) in self.sums.chunks(columns).enumerate() {
            let (down, inner_down) = extent(row * self.block, height);
            weights.extend(
                sums.iter().zip(&across).map(|(&sums, &(across, inner))| {
                    weight(sums, across * down, inner * inner_down)
                }),
            );
        }
        if width * height > MAX_LIMITED_SAMPLES {
            return weights;
        }
        let larger = |a: W, b: W| if b > a { b } else { a };
        let mut above: &[W] = &[];
        for row in weights.chunks_mut(columns) {
            let mut left = W::default();
            for column in 0..row.len() {
                let right = row.get(column + 1).copied().unwrap_or_default();
                let up = above.get(column).copied().unwrap_or_default();
                let limit = larger(larger(left, right), up);
                if limit > W::default() && limit < row[column] {
                    row[column] = limit;
                }
                left = row[column];
            }
            above = row;
        }
        weights
    }

    fn weighted_activities(&self, reciprocal: bool) -> Vec<u64> {
        let least = 256 << (self.bit_depth.bits() - 6);
        let mut weights = self.block_weights(|[spatial, temporal], samples, filtered| {
            let spatial = spatial * 256 / u64::from(filtered.max(1));
            let temporal = 2 * temporal * 256 / u64::from(samples.max(1));
            let activity = (spatial + temporal).max(least);
            if reciprocal {
                (1 << 32) / activity
            } else {
                activity
            }
        });
        for (weight, sums) in weights.iter_mut().zip(&self.sums) {
            *weight *= u64::from(*sums != [0; 2]);
        }
        weights
    }

    /// How visible an error is in each block of a `(columns, rows)` grid of `side`
    /// luma samples: the mean weight of its samples, as the integer `2^32` over the
    /// activity in Q8. A block without activity, as in black bars or a screen
    /// background, has no error to weigh and the visibility 0.
    pub(crate) fn visibility(&self, grid: (usize, usize, usize)) -> Vec<u32> {
        self.grid_means(&self.weighted_activities(true), grid)
    }

    /// Spatio-temporal visual activity per block over `grid` in Q8 (0 where
    /// `sums == [0; 2]`), for perceptual ROI weighting.
    pub(crate) fn spatial_activity(&self, grid: (usize, usize, usize)) -> Vec<u32> {
        self.grid_means(&self.weighted_activities(false), grid)
    }

    /// Spatial high-pass energy per block over `grid` for PSNR-tuned AQ.
    pub(crate) fn spatial_energy(&self, grid: (usize, usize, usize)) -> Vec<u32> {
        let least = 256 << (self.bit_depth.bits() - 6);
        let weights = self.block_weights(|[spatial, _], _, filtered| {
            (spatial * 256 / u64::from(filtered.max(1))).max(least)
        });
        self.grid_means(&weights, grid)
    }

    fn grid_means(
        &self,
        weights: &[u64],
        (columns, rows, side): (usize, usize, usize),
    ) -> Vec<u32> {
        let block = self.block.max(1);
        let overlaps = |count: usize, size: usize| {
            (0..count).flat_map(move |at| {
                let (start, end) = (at * side, ((at + 1) * side).min(size));
                (start / block..end.div_ceil(block)).map(move |part| {
                    let length = ((part + 1) * block).min(end) - (part * block).max(start);
                    (at, part, length as u64)
                })
            })
        };
        let across: Vec<_> = overlaps(columns, self.size.0).collect();
        let mut means = vec![(0, 0); columns * rows];
        for (row, part, height) in overlaps(rows, self.size.1) {
            let weights = weights.chunks(self.size.0.div_ceil(block)).nth(part);
            let weights = weights.unwrap_or_default();
            let means = &mut means[row * columns..][..columns];
            for &(column, part, width) in &across {
                let (sum, samples) = &mut means[column];
                *sum += weights.get(part).copied().unwrap_or(0) * width * height;
                *samples += width * height;
            }
        }
        means
            .into_iter()
            .map(|(sum, samples)| (sum / samples.max(1)) as u32)
            .collect()
    }
}

fn same_format(frame: &SourceFrame, past: &SourceFrame) -> bool {
    past.plane_sizes()[0] == frame.plane_sizes()[0] && past.bit_depth() == frame.bit_depth()
}

/// The luma of `past` if it has the format of `frame`.
fn past_luma<'a, T: ReconSample>(
    frame: &SourceFrame,
    past: Option<&'a SourceFrame>,
) -> Option<PlaneSlice<'a, T>> {
    let past = past.filter(|past| same_format(frame, past))?;
    past.views(past.planes_of()?)[0]
}

/// The quality of Y, U and V in dB: infinite for an exact plane, and NaN for a
/// plane that the video does not have.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Quality {
    /// XPSNR of each plane.
    pub xpsnr: [f64; 3],
    /// PSNR of each plane.
    pub psnr: [f64; 3],
}

impl Quality {
    /// The quality of the planes `coded` of the source planes `source` of
    /// `bit_depth`. Without the `activity` of the source, XPSNR is NaN.
    pub(crate) fn of_planes<T: ReconSample>(
        backend: Option<SimdBackend>,
        activity: Option<&Activity>,
        bit_depth: BitDepth,
        source: [Option<PlaneSlice<'_, T>>; 3],
        coded: [Option<PlaneSlice<'_, T>>; 3],
    ) -> Result<Self> {
        let mut quality = Self {
            xpsnr: [f64::NAN; 3],
            psnr: [f64::NAN; 3],
        };
        let luma = source[0].ok_or(Error::ReconSizeMismatch)?;
        let (width, height) = (luma.width(), luma.height());
        let weights = activity.map(Activity::weights);
        let (block, weights) = weights.unwrap_or_else(|| (width.max(height), vec![f64::NAN]));
        for (plane, pair) in source.into_iter().zip(coded).enumerate() {
            let (source, coded) = match pair {
                (Some(source), Some(coded)) if source.visible_size() == coded.visible_size() => {
                    (source, coded)
                }
                (None, None) => continue,
                _ => return Err(Error::ReconSizeMismatch),
            };
            let block = (
                block * source.width() / width,
                block * source.height() / height,
            );
            let (mut squared, mut weighted) = (0, 0.0);
            let errors = sse_blocks(backend, source, coded, block);
            for (error, weight) in errors.into_iter().zip(&weights) {
                squared += error;
                weighted += error as f64 * weight;
            }
            let samples = source.width() * source.height();
            quality.psnr[plane] = psnr(squared as f64, samples, bit_depth);
            quality.xpsnr[plane] = psnr(weighted, samples, bit_depth);
        }
        Ok(quality)
    }
}

/// PSNR in dB of a plane of `samples` samples of `bit_depth` that have the sum
/// `squared_error` of squared differences. Returns infinity without an error,
/// and NaN for an empty plane.
pub(crate) fn psnr(squared_error: f64, samples: usize, bit_depth: BitDepth) -> f64 {
    let peak = f64::from(bit_depth.max_sample());
    let mse = squared_error / samples as f64;
    10.0 * (peak * peak / mse).log10()
}

/// Measures the frames of a decoded video against their sources.
#[derive(Debug)]
pub struct Evaluator {
    backend: Option<SimdBackend>,
    frame_rate: (u32, u32),
    history: [Option<SourceFrame>; 2],
    frames: u64,
    /// The sums over the frames of the root of the weighted error and of the
    /// error of each plane, both relative to the peak.
    sums: [[f64; 3]; 2],
}

impl Evaluator {
    /// An evaluator of a video of `frame_rate`, as in
    /// [`Config::frame_rate`](crate::Config::frame_rate).
    #[must_use]
    pub fn new(frame_rate: (u32, u32)) -> Self {
        Self {
            backend: crate::simd_backend(),
            frame_rate,
            history: [None, None],
            frames: 0,
            sums: [[0.0; 3]; 2],
        }
    }

    /// Measures `decoded`, the next frame in display order, against its `source`.
    ///
    /// # Errors
    /// Returns [`Error::BitDepthMismatch`] or [`Error::ReconSizeMismatch`] when
    /// the formats of the two frames differ.
    pub fn frame(&mut self, source: SourceFrame, decoded: &SourceFrame) -> Result<Quality> {
        let history = self.history.each_ref().map(Option::as_ref);
        let activity = Activity::new(self.backend, &source, history, self.frame_rate)?;
        let bit_depth = source.bit_depth();
        let pair = source.depth_views().zip(decoded.depth_views());
        let pair = pair.map_err(|_| Error::BitDepthMismatch {
            expected: bit_depth,
            actual: decoded.bit_depth(),
        })?;
        let quality = by_depth!(pair, (source, decoded) => {
            Quality::of_planes(self.backend, Some(&activity), bit_depth, source, decoded)?
        });
        for (sums, (planes, scale)) in self
            .sums
            .iter_mut()
            .zip([(quality.xpsnr, 20.0), (quality.psnr, 10.0)])
        {
            for (sum, value) in sums.iter_mut().zip(planes) {
                *sum += 10f64.powf(-value / scale);
            }
        }
        self.frames += 1;
        self.history.rotate_right(1);
        self.history[0] = Some(source);
        Ok(quality)
    }

    /// The quality of all frames so far: XPSNR of the mean root of the weighted
    /// error, and PSNR of the mean error. NaN without a frame.
    #[must_use]
    pub fn video(&self) -> Quality {
        let pooled = |sums: [f64; 3], scale: f64| {
            sums.map(|sum| -scale * (sum / self.frames as f64).log10())
        };
        Quality {
            xpsnr: pooled(self.sums[0], 20.0),
            psnr: pooled(self.sums[1], 10.0),
        }
    }
}

#[cfg(test)]
#[path = "xpsnr_tests.rs"]
mod tests;
