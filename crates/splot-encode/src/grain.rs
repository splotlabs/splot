// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Film grain estimation: the § 5.18.10.2 model of the noise of a key frame
//! source, which § 7.21.7 synthesizes at the decoder.
//!
//! The noise of a block is the residual of its least-squares plane. A block
//! is flat when its residual-to-Laplacian ratio and directional balance match
//! the quietest blocks of the plane, its Laplacian stays within
//! [`MAX_LAP_SPAN`] of that floor, and its residual stays within the lower
//! tail of its intensity cell. The flat blocks give the noise deviation of
//! each intensity, the autoregressive filter ([`ar`]) and the chroma scaling
//! index; a § 7.21.7 synthesis on a flat frame converts each deviation into a
//! scaling.

use crate::headers::{MAX_FILM_GRAIN_POINTS, encode_film_grain_obu};
use splot_core::headers::film_grain::{FilmGrainModel, FilmGrainScalingPoint};
use splot_core::headers::sequence::ChromaFormatIdc;
use splot_core::types::ExtendedLayerId;
use splot_recon::{PixelFormat, ReconSample};

use crate::config::{Config, FilmGrainBlockSize};
use crate::error::{Error, Result, coding};
use crate::frame::{SourceFrame, SourcePlanes};

#[path = "grain_ar.rs"]
mod ar;
#[path = "grain_denoise.rs"]
mod denoise;
#[path = "grain_slots.rs"]
mod slots;

#[cfg(test)]
pub(crate) use ar::apply_film_grain;
pub(crate) use denoise::denoise_frame as denoise;
pub(crate) use slots::GrainSession;

/// Luma side of a noise block; a chroma block is its co-located area.
const BLOCK: usize = 16;
/// Intensity bins of each scaling function, over the 8-bit sample range.
const BINS: usize = 16;
/// Blocks a cell needs for a flatness limit of its own, and minimum anchor size.
const MIN_BLOCKS: usize = 8;
/// Inverse fraction of a plane's blocks used as the quietest-block anchor.
const ANCHOR_DIVISOR: usize = 32;
/// Minimum flat blocks in an intensity bin when any bin meets it.
const MIN_BIN_BLOCKS: usize = 3;
/// The noise standard deviation, in 8-bit samples, below which a plane gets
/// no grain.
const MIN_SIGMA: f64 = 1.0;
/// Sampling-spread multiplier on `1 / sqrt(lap_samples)` for the upper bound
/// of a block's plane-to-Laplacian ratio above the anchor median.
const RATIO_SPREAD: f64 = 2.5;
/// Physical lower and upper bounds on the plane-to-Laplacian ratio of
/// stationary film grain, rejecting uniform Nyquist checkerboard (`6/16`) and
/// coherent stripe/edge texture when it covers the whole frame.
const MIN_NOISE_RATIO: f64 = 0.5;
/// See [`MIN_NOISE_RATIO`].
const MAX_NOISE_RATIO: f64 = 4.0;
/// Largest anchor directional log-ratio `|ln(dh / dv)|` accepted as
/// stationary film grain (`e:1` horizontal/vertical balance).
const MAX_NOISE_ANISO: f64 = 1.0;
/// Sampling-spread multiplier on `1 / sqrt(lap_samples)` for the log-ratio of
/// horizontal to vertical second differences around the anchor median.
const ANISO_SPREAD: f64 = 3.75;
/// Largest multiple of the anchor Laplacian floor accepted as flat noise,
/// allowing intensity-dependent grain while rejecting dense 2D texture.
const MAX_LAP_SPAN: f64 = 4.0;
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
/// Minimum denoised plane-fit residual deviation, on the 8-bit scale, accepted
/// as a flat block when fitting on `source - denoised`. Keeps smooth shading
/// while rejecting sharp edges and dense texture.
const DENOISED_FLAT_FLOOR: f64 = 4.0;
/// Multiple of the quietest-block denoised plane-fit deviation accepted as
/// flat when fitting on `source - denoised`, so heavily noisy frames with
/// uniform residual noise keep their flat blocks.
const DENOISED_FLAT_SPAN: f64 = 3.0;

/// The noise of one block of one plane.
#[derive(Clone, Copy)]
struct Block {
    /// Mean sample, on the 8-bit scale.
    mean: f64,
    /// Residual standard deviation, in samples of the frame's bit depth.
    sigma: f64,
    /// Separable 3x3 Laplacian noise estimate, in frame samples.
    lap: f64,
    /// Log ratio of horizontal to vertical 3-tap second-difference RMS.
    aniso: f64,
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

/// A frame to model for film grain, paired with its pre-denoise original when
/// [`Config::denoise_noise_level`] is active.
#[derive(Clone, Copy)]
pub(crate) struct GrainInput<'a> {
    pub(crate) frame: &'a SourceFrame,
    pub(crate) original: Option<&'a SourceFrame>,
}

impl<'a> GrainInput<'a> {
    pub(crate) const fn new(frame: &'a SourceFrame, original: Option<&'a SourceFrame>) -> Self {
        Self { frame, original }
    }
}

/// Synthesis modes of a § 5.18.10.2 film grain model derived from [`Config`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct GrainModes {
    pub(crate) block_size: FilmGrainBlockSize,
    pub(crate) overlap: bool,
    pub(crate) clip_to_restricted_range: bool,
    pub(crate) mc_identity: bool,
}

impl GrainModes {
    /// Derives the film-grain synthesis modes from `config`.
    pub(crate) const fn from_config(config: &Config) -> Self {
        let (clip_to_restricted_range, mc_identity) = config.content.film_grain_clipping();
        Self {
            block_size: config.film_grain_block_size,
            overlap: config.film_grain_overlap,
            clip_to_restricted_range,
            mc_identity,
        }
    }
}

/// Estimates and serializes the `OBU_FILM_GRAIN` of `frame`, or returns
/// `(false, empty)` when the frame has no noise above [`MIN_SIGMA`].
#[cold]
#[inline(never)]
pub(crate) fn estimate_obu(
    frame: &SourceFrame,
    chroma: PixelFormat,
    chroma_idc: ChromaFormatIdc,
    modes: GrainModes,
    xlayer: ExtendedLayerId,
) -> Result<(bool, Vec<u8>)> {
    estimate_obu_with_original(
        GrainInput::new(frame, None),
        chroma,
        chroma_idc,
        modes,
        xlayer,
    )
}

/// Estimates and serializes the `OBU_FILM_GRAIN` from `input`.
#[cold]
#[inline(never)]
pub(crate) fn estimate_obu_with_original(
    input: GrainInput<'_>,
    chroma: PixelFormat,
    chroma_idc: ChromaFormatIdc,
    modes: GrainModes,
    xlayer: ExtendedLayerId,
) -> Result<(bool, Vec<u8>)> {
    let Some(model) = estimate_with_original(input, chroma, modes)? else {
        return Ok((false, Vec::new()));
    };
    let obu = encode_film_grain_obu(chroma_idc, &model, xlayer).map_err(coding("film grain"))?;
    Ok((true, obu))
}

/// The film grain model of the noise in `frame` of `chroma`, or `None` when
/// every plane's noise stays under [`MIN_SIGMA`]. 4:2:0 keeps both chroma
/// planes when either is noisy (§ 6.17.10.2); a chroma plane without noise
/// then gets one point of scaling 0, which adds no noise (§ 7.21.7.5).
#[cfg(test)]
#[cold]
#[inline(never)]
pub(crate) fn estimate(
    frame: &SourceFrame,
    chroma: PixelFormat,
    modes: GrainModes,
) -> Result<Option<FilmGrainModel>> {
    estimate_with_original(GrainInput::new(frame, None), chroma, modes)
}

/// Fits a film grain model from `input`: uses `original - frame` (with `frame`
/// as the intensity bin signal) when `input.original` is `Some`, or `frame`
/// directly otherwise.
#[cold]
#[inline(never)]
pub(crate) fn estimate_with_original(
    input: GrainInput<'_>,
    chroma: PixelFormat,
    modes: GrainModes,
) -> Result<Option<FilmGrainModel>> {
    let (frame, original) = (input.frame, input.original);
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
    let from_residual = original.is_some();
    let planes = match frame.planes() {
        SourcePlanes::Eight(samples) => {
            plane_noises(samples, original, sizes.len(), (grid, sub), unit)?
        }
        SourcePlanes::Ten(samples) => {
            plane_noises(samples, original, sizes.len(), (grid, sub), unit)?
        }
    };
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
    let mut model = model_shape(fit.lag, [noisy[0], noisy[1] || pad, noisy[2] || pad], modes);
    let gains = ar::calibrate(&mut model, &fit, chroma, bit_depth, from_residual)?;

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
                ) = (points, index);
            }
            _ => {
                (
                    model.point_cr,
                    (model.cr_mult, model.cr_luma_mult, model.cr_offset),
                ) = (points, index);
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

/// A model of AR lag `lag` and synthesis `modes` with the single point
/// `(128, 0)` in each plane that `points` marks, the default chroma index,
/// and every other field 0, empty or absent.
fn model_shape(lag: u8, points: [bool; 3], modes: GrainModes) -> FilmGrainModel {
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
    model.overlap_flag = modes.overlap;
    model.clip_to_restricted_range = modes.clip_to_restricted_range;
    model.mc_identity = modes.clip_to_restricted_range && modes.mc_identity;
    model.film_grain_block_size = modes.block_size.is_32();
    model
}

/// Fits a least-squares plane `(mean, slope_x, slope_y)` to a `block_w x
/// block_h` block read via `at`.
fn fit_plane(block_w: usize, block_h: usize, at: impl Fn(usize, usize) -> f64) -> (f64, f64, f64) {
    let count = (block_w * block_h) as f64;
    let center = |side: usize| (side as f64 - 1.0) / 2.0;
    let (center_x, center_y) = (center(block_w), center(block_h));
    let moment = |side: usize| count * (side * side - 1) as f64 / 12.0;
    let (moment_x, moment_y) = (moment(block_w), moment(block_h));
    let (mut sum, mut sum_x, mut sum_y) = (0.0, 0.0, 0.0);
    for y in 0..block_h {
        for x in 0..block_w {
            let value = at(x, y);
            sum += value;
            sum_x += (x as f64 - center_x) * value;
            sum_y += (y as f64 - center_y) * value;
        }
    }
    (sum / count, sum_x / moment_x, sum_y / moment_y)
}

/// Computes the separable 3x3 Laplacian noise estimate and horizontal/vertical
/// second-difference log anisotropy over a `block_w x block_h` block.
fn block_lap_aniso(block_w: usize, block_h: usize, at: impl Fn(usize, usize) -> f64) -> (f64, f64) {
    let (mut lap_e, mut dh_e, mut dv_e) = (0.0, 0.0, 0.0);
    for y in 1..block_h - 1 {
        for x in 1..block_w - 1 {
            let v = at(x - 1, y - 1) - 2.0 * at(x, y - 1) + at(x + 1, y - 1) - 2.0 * at(x - 1, y)
                + 4.0 * at(x, y)
                - 2.0 * at(x + 1, y)
                + at(x - 1, y + 1)
                - 2.0 * at(x, y + 1)
                + at(x + 1, y + 1);
            lap_e += v * v;
        }
    }
    for y in 0..block_h {
        for x in 1..block_w - 1 {
            let v = at(x - 1, y) - 2.0 * at(x, y) + at(x + 1, y);
            dh_e += v * v;
        }
    }
    for y in 1..block_h - 1 {
        for x in 0..block_w {
            let v = at(x, y - 1) - 2.0 * at(x, y) + at(x, y + 1);
            dv_e += v * v;
        }
    }
    let lap_n = ((block_w - 2) * (block_h - 2)) as f64;
    let lap = (lap_e / lap_n).sqrt() / 6.0;
    let dh = (dh_e / ((block_h * (block_w - 2)) as f64 * 6.0)).sqrt();
    let dv = (dv_e / (((block_h - 2) * block_w) as f64 * 6.0)).sqrt();
    let aniso = if dh > 0.0 && dv > 0.0 {
        (dh / dv).ln()
    } else {
        0.0
    };
    (lap, aniso)
}

/// Divides each flat block's residual samples by its block standard deviation.
fn normalize_flat_residuals(
    residual: &mut [f32],
    blocks: &[Block],
    width: usize,
    (block_w, block_h): (usize, usize),
    cols: usize,
) {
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
}

/// The noise of the first `count` of `planes`, from the residual of `original`
/// when it is given. `grid` counts the blocks and `sub` is the chroma
/// subsampling.
fn plane_noises<T: ReconSample>(
    planes: [(&[T], usize); 3],
    original: Option<&SourceFrame>,
    count: usize,
    (grid, sub): ((usize, usize), (usize, usize)),
    unit: f64,
) -> Result<Vec<PlaneNoise>> {
    let original = original
        .map(|frame| frame.planes_of::<T>().ok_or(Error::FrameConfigMismatch))
        .transpose()?;
    let mut noises: Vec<PlaneNoise> = Vec::with_capacity(count);
    for (plane, (samples, width)) in planes.into_iter().take(count).enumerate() {
        let (block, luma) = match noises.first() {
            Some(luma) => (
                (BLOCK >> sub.0, BLOCK >> sub.1),
                Some(luma.blocks.as_slice()),
            ),
            None => ((BLOCK, BLOCK), None),
        };
        noises.push(match original {
            Some(original) => {
                plane_noise_residual(original[plane].0, samples, width, block, grid, unit, luma)
            }
            None => plane_noise(samples, width, block, grid, unit, luma),
        });
    }
    Ok(noises)
}

/// The block noise of a plane of row length `width`: each `block` of the
/// `grid` minus its least-squares plane, with the flat blocks marked; a
/// chroma plane passes the `luma` blocks.
fn plane_noise<T: ReconSample>(
    samples: &[T],
    width: usize,
    block: (usize, usize),
    grid: (usize, usize),
    unit: f64,
    luma: Option<&[Block]>,
) -> PlaneNoise {
    let (block_w, block_h) = block;
    let (cols, rows) = grid;
    let count = (block_w * block_h) as f64;
    let (center_x, center_y) = ((block_w as f64 - 1.0) / 2.0, (block_h as f64 - 1.0) / 2.0);
    let mut residual = vec![0.0f32; samples.len()];
    let mut blocks = Vec::with_capacity(cols * rows);
    for top in (0..rows).map(|row| row * block_h) {
        for left in (0..cols).map(|col| col * block_w) {
            let at = |x: usize, y: usize| f64::from(samples[(top + y) * width + left + x].to_u16());
            let (mean, slope_x, slope_y) = fit_plane(block_w, block_h, at);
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
            let (lap, aniso) = block_lap_aniso(block_w, block_h, at);
            blocks.push(Block {
                mean: mean / unit,
                sigma: (energy / (count - 3.0)).sqrt(),
                lap,
                aniso,
                flat: false,
            });
        }
    }
    let lap_n = ((block_w - 2) * (block_h - 2)) as f64;
    mark_flat(&mut blocks, count - 3.0, lap_n, luma, None);
    normalize_flat_residuals(&mut residual, &blocks, width, block, cols);
    PlaneNoise {
        width,
        block,
        cols,
        blocks,
        residual,
    }
}

/// Block noise extracted directly from `source - denoised`, using `denoised`
/// as the intensity bin signal and gating flat blocks by the denoised plane's
/// own plane-fit residual so edge leakage is excluded.
#[cold]
#[inline(never)]
fn plane_noise_residual<T: ReconSample>(
    source: &[T],
    denoised: &[T],
    width: usize,
    block: (usize, usize),
    grid: (usize, usize),
    unit: f64,
    luma: Option<&[Block]>,
) -> PlaneNoise {
    let (block_w, block_h) = block;
    let (cols, rows) = grid;
    let count = (block_w * block_h) as f64;
    let (center_x, center_y) = ((block_w as f64 - 1.0) / 2.0, (block_h as f64 - 1.0) / 2.0);
    let mut residual = vec![0.0f32; denoised.len()];
    let mut blocks = Vec::with_capacity(cols * rows);
    let mut denoised_sigmas = Vec::with_capacity(cols * rows);
    for top in (0..rows).map(|row| row * block_h) {
        for left in (0..cols).map(|col| col * block_w) {
            let value = |plane: &[T], index: usize| f64::from(plane[index].to_u16());
            let at_d = |x: usize, y: usize| value(denoised, (top + y) * width + left + x);
            let (mean_d, slope_x, slope_y) = fit_plane(block_w, block_h, at_d);
            let mut denoised_e = 0.0;
            let mut r_sum = 0.0;
            for y in 0..block_h {
                for x in 0..block_w {
                    let idx = (top + y) * width + left + x;
                    let dv = value(denoised, idx);
                    let d_res = dv
                        - mean_d
                        - slope_x * (x as f64 - center_x)
                        - slope_y * (y as f64 - center_y);
                    denoised_e += d_res * d_res;
                    r_sum += value(source, idx) - dv;
                }
            }
            denoised_sigmas.push((denoised_e / (count - 3.0)).sqrt());
            let r_mean = r_sum / count;
            let mut energy = 0.0;
            for y in 0..block_h {
                for x in 0..block_w {
                    let idx = (top + y) * width + left + x;
                    let noise = value(source, idx) - value(denoised, idx) - r_mean;
                    residual[idx] = noise as f32;
                    energy += noise * noise;
                }
            }
            let at_r = |x: usize, y: usize| f64::from(residual[(top + y) * width + left + x]);
            let (lap, aniso) = block_lap_aniso(block_w, block_h, at_r);
            blocks.push(Block {
                mean: mean_d / unit,
                sigma: (energy / (count - 1.0)).sqrt(),
                lap,
                aniso,
                flat: false,
            });
        }
    }
    let lap_n = ((block_w - 2) * (block_h - 2)) as f64;
    let eligible = denoised_flat_mask(&denoised_sigmas, unit);
    mark_flat(&mut blocks, count - 1.0, lap_n, luma, Some(&eligible));
    normalize_flat_residuals(&mut residual, &blocks, width, block, cols);
    PlaneNoise {
        width,
        block,
        cols,
        blocks,
        residual,
    }
}

/// Block noise of a flat calibration synthesis without plane subtraction
/// (1-DOF block mean removed), matching [`plane_noise_residual`].
#[cold]
#[inline(never)]
fn plane_noise_direct(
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
    let mut residual = vec![0.0f32; samples.len()];
    let mut blocks = Vec::with_capacity(cols * rows);
    for top in (0..rows).map(|row| row * block_h) {
        for left in (0..cols).map(|col| col * block_w) {
            let mut sum = 0.0;
            for y in 0..block_h {
                for x in 0..block_w {
                    sum += f64::from(samples[(top + y) * width + left + x]);
                }
            }
            let mean = sum / count;
            let mut energy = 0.0;
            for y in 0..block_h {
                for x in 0..block_w {
                    let idx = (top + y) * width + left + x;
                    let value = f64::from(samples[idx]) - mean;
                    residual[idx] = value as f32;
                    energy += value * value;
                }
            }
            let at_r = |x: usize, y: usize| f64::from(residual[(top + y) * width + left + x]);
            let (lap, aniso) = block_lap_aniso(block_w, block_h, at_r);
            blocks.push(Block {
                mean: mean / unit,
                sigma: (energy / (count - 1.0)).sqrt(),
                lap,
                aniso,
                flat: false,
            });
        }
    }
    let lap_n = ((block_w - 2) * (block_h - 2)) as f64;
    mark_flat(&mut blocks, count - 1.0, lap_n, luma, None);
    normalize_flat_residuals(&mut residual, &blocks, width, block, cols);
    PlaneNoise {
        width,
        block,
        cols,
        blocks,
        residual,
    }
}

/// Marks blocks whose denoised plane-fit deviation stays within
/// `max(DENOISED_FLAT_FLOOR * unit, DENOISED_FLAT_SPAN * anchor_median)`.
fn denoised_flat_mask(sigmas: &[f64], unit: f64) -> Vec<bool> {
    if sigmas.is_empty() {
        return Vec::new();
    }
    let mut sorted = sigmas.to_vec();
    sorted.sort_by(f64::total_cmp);
    let anchor_len = (sorted.len() / ANCHOR_DIVISOR)
        .max(MIN_BLOCKS)
        .min(sorted.len());
    let floor = sorted[anchor_len / 2];
    let limit = (DENOISED_FLAT_FLOOR * unit).max(DENOISED_FLAT_SPAN * floor);
    sigmas.iter().map(|&s| s <= limit).collect()
}

/// Marks the flat blocks of a plane.
///
/// The quietest blocks by the degrees-of-freedom weighted product of plane
/// residual and Laplacian give an unbiased baseline for the noise's
/// `sigma / lap` ratio, directional balance and Laplacian floor. Blocks that
/// stay within the sampling bounds of that baseline and within
/// [`MAX_LAP_SPAN`] of the floor are trimmed per intensity cell against the
/// cell's lower-tail limit when the cell has at least [`MIN_BLOCKS`]
/// candidates.
fn mark_flat(
    blocks: &mut [Block],
    freedom: f64,
    lap_n: f64,
    luma: Option<&[Block]>,
    eligible: Option<&[bool]>,
) {
    let allowed = |index: usize| eligible.is_none_or(|mask| mask[index]);
    let mut nonzero: Vec<usize> = blocks
        .iter()
        .enumerate()
        .filter(|&(index, block)| allowed(index) && block.lap > 0.0 && block.sigma > 0.0)
        .map(|(index, _)| index)
        .collect();
    if nonzero.is_empty() {
        for (index, block) in blocks.iter_mut().enumerate() {
            block.flat = allowed(index) && block.sigma == 0.0;
        }
        return;
    }
    let score = |index: usize| {
        let block = blocks[index];
        freedom * block.sigma.ln() + lap_n * block.lap.ln()
    };
    nonzero.sort_by(|&a, &b| score(a).total_cmp(&score(b)));
    let anchor_len = (nonzero.len() / ANCHOR_DIVISOR)
        .max(MIN_BLOCKS)
        .min(nonzero.len());
    let anchor = &nonzero[..anchor_len];
    let median = |mut values: Vec<f64>| {
        values.sort_by(f64::total_cmp);
        values[values.len() / 2]
    };
    let ratio_base = median(
        anchor
            .iter()
            .map(|&i| blocks[i].sigma / blocks[i].lap)
            .collect(),
    )
    .clamp(1.0, MAX_NOISE_RATIO);
    let lap_floor = median(anchor.iter().map(|&i| blocks[i].lap).collect());
    let aniso_base = median(anchor.iter().map(|&i| blocks[i].aniso).collect())
        .clamp(-MAX_NOISE_ANISO, MAX_NOISE_ANISO);
    let inv_root = 1.0 / lap_n.sqrt();
    let ratio_limit = ratio_base * (1.0 + RATIO_SPREAD * inv_root);
    let aniso_limit = ANISO_SPREAD * inv_root;
    let lap_limit = MAX_LAP_SPAN * lap_floor;

    let candidates: Vec<bool> = blocks
        .iter()
        .enumerate()
        .map(|(index, block)| {
            if !allowed(index) {
                return false;
            }
            if block.sigma == 0.0 {
                return true;
            }
            if block.lap <= 0.0 {
                return false;
            }
            let ratio = block.sigma / block.lap;
            (MIN_NOISE_RATIO..=ratio_limit).contains(&ratio)
                && block.lap <= lap_limit
                && (block.aniso - aniso_base).abs() <= aniso_limit
        })
        .collect();

    let white = 1.0 / (2.0 * freedom).sqrt();
    let cell = |index: usize, block: &Block| match luma.and_then(|luma| luma.get(index)) {
        Some(luma) => bin(block.mean) / 2 * (BINS / 2) + bin(luma.mean) / 2,
        None => bin(block.mean),
    };
    let mut cells = vec![Vec::new(); BINS * BINS / 4];
    for (index, block) in blocks.iter().enumerate() {
        if candidates[index] && block.sigma > 0.0 {
            cells[cell(index, block)].push(block.sigma);
        }
    }
    let limits: Vec<Option<f64>> = cells
        .into_iter()
        .map(|mut sigmas| {
            if sigmas.len() < MIN_BLOCKS {
                return None;
            }
            sigmas.sort_by(f64::total_cmp);
            let (decile, quartile) = (sigmas[sigmas.len() / 10], sigmas[sigmas.len() / 4]);
            let deviation = ((quartile - decile) / DECILE_TO_QUARTILE).max(quartile * white);
            Some(quartile + FLAT_DEVIATIONS * deviation)
        })
        .collect();
    for index in 0..blocks.len() {
        if !candidates[index] {
            blocks[index].flat = false;
            continue;
        }
        let limit = limits[cell(index, &blocks[index])];
        blocks[index].flat = limit.is_none_or(|limit| blocks[index].sigma <= limit);
    }
}

/// The intensity bin of an index on the 8-bit scale.
fn bin(index: f64) -> usize {
    (index.max(0.0) as usize * BINS / 256).min(BINS - 1)
}

/// The `(point value, RMS deviation)` of each intensity bin of the
/// `(index, deviation)` blocks; the value is the mean index of the bin.
/// Sparse bins below [`MIN_BIN_BLOCKS`] are dropped when another bin meets it.
fn bin_noise(blocks: impl Iterator<Item = (f64, f64)>) -> Vec<(u8, f64)> {
    let mut sums = [(0.0, 0.0, 0usize); BINS];
    for (index, sigma) in blocks {
        let sum = &mut sums[bin(index)];
        *sum = (sum.0 + index, sum.1 + sigma * sigma, sum.2 + 1);
    }
    let min_count = if sums.iter().any(|&(_, _, count)| count >= MIN_BIN_BLOCKS) {
        MIN_BIN_BLOCKS
    } else {
        1
    };
    sums.iter()
        .filter(|&&(_, _, count)| count >= min_count)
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
    let slopes = ar::solve(normal, rhs)
        .map(|s| [s[0], s[1], s[2]])
        .or_else(|| single_predictor_fit(blocks));
    let Some(slopes) = slopes else {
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
    let (z_min, z_max) = blocks
        .iter()
        .map(|&(luma, chroma, _)| u * luma + v * chroma)
        .fold((f64::MAX, f64::MIN), |(low, high), z| {
            (low.min(z), high.max(z))
        });
    let z_span = z_max - z_min;
    let mut k = (127.0 / 64.0 / u.abs().max(v.abs())).min(255.0 / z_span.max(f64::EPSILON));
    if z_max > 0.0 {
        k = k.min(510.0 / z_max);
    }
    if z_min < 0.0 {
        k = k.min(254.0 / -z_min);
    }
    let mult = |slope: f64| (128.0 + (64.0 * k * slope).round()).clamp(0.0, 255.0) as u8;
    let (luma_mult, chroma_mult) = (mult(u), mult(v));
    let start = blocks
        .iter()
        .map(|&(luma, chroma, _)| {
            (luma * (f64::from(luma_mult) - 128.0) + chroma * (f64::from(chroma_mult) - 128.0))
                / 64.0
        })
        .fold(f64::MAX, f64::min);
    let offset = (256.0 - start.floor()).clamp(0.0, 511.0) as u16;
    (chroma_mult, luma_mult, offset)
}

/// Best single-predictor linear fit `[u, v, c]` when the full `(luma, chroma, 1)`
/// normal system is singular (for example when chroma mean is constant).
fn single_predictor_fit(blocks: &[(f64, f64, f64)]) -> Option<[f64; 3]> {
    let n = blocks.len() as f64;
    if n == 0.0 {
        return None;
    }
    let my = blocks.iter().map(|b| b.2).sum::<f64>() / n;
    let fit_one = |select: fn(&(f64, f64, f64)) -> f64| -> Option<(f64, f64, f64)> {
        let mx = blocks.iter().map(select).sum::<f64>() / n;
        let (mut xx, mut xy) = (0.0, 0.0);
        for b in blocks {
            let dx = select(b) - mx;
            xx += dx * dx;
            xy += dx * (b.2 - my);
        }
        (xx > 1e-12).then(|| {
            let slope = xy / xx;
            let intercept = my - slope * mx;
            let sse = blocks
                .iter()
                .map(|b| {
                    let e = b.2 - slope * select(b) - intercept;
                    e * e
                })
                .sum();
            (slope, intercept, sse)
        })
    };
    let luma = fit_one(|b| b.0).map(|(u, c, sse)| ([u, 0.0, c], sse));
    let chroma = fit_one(|b| b.1).map(|(v, c, sse)| ([0.0, v, c], sse));
    match (luma, chroma) {
        (Some(a), Some(b)) => Some(if a.1 <= b.1 { a.0 } else { b.0 }),
        (Some(a), None) => Some(a.0),
        (None, Some(b)) => Some(b.0),
        (None, None) => None,
    }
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
