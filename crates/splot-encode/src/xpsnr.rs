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
        Ok(Self { size, block, sums })
    }

    /// The side of the luma blocks and their weights.
    fn weights(&self, bit_depth: BitDepth) -> (usize, Vec<f64>) {
        let (width, height) = self.size;
        let samples = width * height;
        if self.block < 4 {
            return (width.max(height), vec![1.0]);
        }
        let reach = if samples > MAX_FINE_SAMPLES { 2 } else { 1 };
        let depth = i32::from(bit_depth.bits());
        let ratio = (samples as f64 / UHD).max(1e-5);
        let mean_activity = (16.0 * f64::from(2 * depth - 9).exp2() / ratio.sqrt()).sqrt();
        let least = f64::from(depth - 6).exp2();
        let length_and_filtered = |start: usize, end: usize| {
            let length = self.block.min(end - start);
            let first = if start == 0 { reach } else { 0 };
            let last = if start + length == end { reach } else { 0 };
            (length as f64, length as f64 - (first + last) as f64)
        };
        let columns = width.div_ceil(self.block);
        let mut weights: Vec<f64> = self
            .sums
            .iter()
            .enumerate()
            .map(|(at, &[spatial, temporal])| {
                let (across, inner_across) = length_and_filtered(at % columns * self.block, width);
                let (down, inner_down) = length_and_filtered(at / columns * self.block, height);
                let activity = if inner_across > 0.0 && inner_down > 0.0 {
                    let spatial = spatial as f64 / (inner_across * inner_down);
                    (spatial + 2.0 * temporal as f64 / (across * down)).max(least)
                } else {
                    1.0
                };
                mean_activity / activity
            })
            .collect();
        if samples <= MAX_LIMITED_SAMPLES {
            for at in 0..weights.len() {
                let column = at % columns;
                let neighbours = [
                    (column > 0).then(|| weights[at - 1]),
                    (column + 1 < columns)
                        .then(|| weights.get(at + 1).copied())
                        .flatten(),
                    at.checked_sub(columns).map(|above| weights[above]),
                ];
                if let Some(limit) = neighbours.into_iter().flatten().reduce(f64::max) {
                    weights[at] = weights[at].min(limit);
                }
            }
        }
        (self.block, weights)
    }
}

/// The luma of `past` if it has the format of `frame`.
fn past_luma<'a, T: ReconSample>(
    frame: &SourceFrame,
    past: Option<&'a SourceFrame>,
) -> Option<PlaneSlice<'a, T>> {
    let past = past.filter(|past| {
        past.plane_sizes()[0] == frame.plane_sizes()[0] && past.bit_depth() == frame.bit_depth()
    })?;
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
        let weights = activity.map(|activity| activity.weights(bit_depth));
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
