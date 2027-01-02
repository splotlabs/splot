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

use crate::headers::MAX_FILM_GRAIN_POINTS;
#[cfg(test)]
use crate::headers::encode_film_grain_obu;
use splot_core::headers::film_grain::{FilmGrainModel, FilmGrainScalingPoint};
#[cfg(test)]
use splot_core::headers::sequence::ChromaFormatIdc;
use splot_core::simd::SimdBackend;
#[cfg(test)]
use splot_core::types::ExtendedLayerId;
use splot_recon::{PixelFormat, ReconSample};

use crate::config::{Config, FilmGrainBlockSize};
#[cfg(test)]
use crate::error::coding;
use crate::error::{Error, Result};
use crate::frame::{SourceFrame, SourcePlanes};

#[path = "grain_ar.rs"]
mod ar;
#[path = "grain_denoise.rs"]
mod denoise;
#[path = "grain_slots.rs"]
mod slots;

#[cfg(test)]
pub(crate) use ar::apply_film_grain;
pub(crate) use denoise::denoise_with_history;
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
    pub(crate) fast_calibration: bool,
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
            fast_calibration: config.film_grain_update && config.preset.get() >= 4,
        }
    }
}

/// The encoded `OBU_FILM_GRAIN` of `input`, empty below [`MIN_SIGMA`].
#[cfg(test)]
#[cold]
#[inline(never)]
pub(crate) fn estimate_obu(
    backend: SimdBackend,
    input: GrainInput<'_>,
    chroma: PixelFormat,
    chroma_idc: ChromaFormatIdc,
    modes: GrainModes,
    xlayer: ExtendedLayerId,
) -> Result<Vec<u8>> {
    let Some(model) = estimate_with_cache(backend, input, chroma, modes, None)? else {
        return Ok(Vec::new());
    };
    encode_film_grain_obu(chroma_idc, &model, xlayer).map_err(coding("film grain"))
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
    let input = GrainInput::new(frame, None);
    estimate_with_original(crate::test_simd_backend(), input, chroma, modes)
}

/// Fits a film grain model from `input`: uses `original - frame` (with `frame`
/// as the intensity bin signal) when `input.original` is `Some`, or `frame`
/// directly otherwise.
#[cold]
#[inline(never)]
pub(crate) fn estimate_with_original(
    backend: SimdBackend,
    input: GrainInput<'_>,
    chroma: PixelFormat,
    modes: GrainModes,
) -> Result<Option<FilmGrainModel>> {
    estimate_with_cache(backend, input, chroma, modes, None)
}

#[cold]
#[inline(never)]
pub(super) fn estimate_with_cache(
    backend: SimdBackend,
    input: GrainInput<'_>,
    chroma: PixelFormat,
    modes: GrainModes,
    cache: Option<&mut ar::CalibrationCache>,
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
    let count = sizes.len();
    let shape = (grid, sub);
    let planes = match frame.planes() {
        SourcePlanes::Eight(samples) => {
            plane_noises(backend, samples, original, count, shape, unit)?
        }
        SourcePlanes::Ten(samples) => plane_noises(backend, samples, original, count, shape, unit)?,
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
    let fit = ar::fit(backend, &planes, noisy, sub);
    let mut model = model_shape(fit.lag, [noisy[0], noisy[1] || pad, noisy[2] || pad], modes);
    let side = ar::calibration_side(modes.fast_calibration);
    let calib_flags = (from_residual, modes.fast_calibration);
    let gains = match frame.planes() {
        SourcePlanes::Eight(_) => {
            let flat = match cache {
                Some(cache) => cache.get_eight(backend, chroma, side)?,
                None => {
                    std::sync::Arc::new(ar::flat_frame::<u8>(backend, chroma, bit_depth, side)?)
                }
            };
            ar::calibrate::<u8>(
                backend,
                &mut model,
                &fit,
                &flat,
                (chroma, bit_depth, side),
                calib_flags,
            )?
        }
        SourcePlanes::Ten(_) => {
            let flat = match cache {
                Some(cache) => cache.get_ten(backend, chroma, bit_depth, side)?,
                None => {
                    std::sync::Arc::new(ar::flat_frame::<u16>(backend, chroma, bit_depth, side)?)
                }
            };
            ar::calibrate::<u16>(
                backend,
                &mut model,
                &fit,
                &flat,
                (chroma, bit_depth, side),
                calib_flags,
            )?
        }
    };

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
    let from_luma = !chroma.is_monochrome()
        && noisy == [true; 3]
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

struct BlockStats {
    mean: f64,
    slope: [f64; 2],
    noise_mean: f64,
    noise_energy: f64,
    lap: f64,
    aniso: f64,
}

/// All blocks have sides 8 or 16. The Laplacian is the vertical second
/// difference of the horizontal second difference. Removing the mean
/// leaves these integer differences unchanged, even for signed residuals.
/// The maximum absolute mixed difference for signed residuals is 16 × 1023.
/// Square in pairs of i32 and widen before adding across rows. The block area
/// is a power of two, so centering the energy after accumulation is exact.
#[inline(always)]
fn block_stats<S: fearless_simd::Simd, T: ReconSample>(
    simd: S,
    samples: &[T],
    original: Option<&[T]>,
    stride: usize,
    (w, h): (usize, usize),
) -> BlockStats {
    use fearless_simd::{SimdBase as _, SimdInt as _, SimdIntWiden as _, i16x16, i32x8, u64x4};
    let ([sum, sx, sy], [signal, energy], [lap_e, dh_e, dv_e]) = {
        let interior = i16x16::load_array(
            simd,
            core::array::from_fn(|i| if i > 16 - w && i < 15 { -1 } else { 0 }),
        );
        let dx = i16x16::load_array(simd, core::array::from_fn(|i| (2 * i + w) as i16 - 31));
        let zero = i16x16::splat(simd, 0);
        let (mut cols, mut noise) = (zero, zero);
        let (mut vertical, mut power) = (i32x8::splat(simd, 0), i32x8::splat(simd, 0));
        let (mut lap, mut dh, mut dv) = (
            u64x4::splat(simd, 0),
            u64x4::splat(simd, 0),
            u64x4::splat(simd, 0),
        );
        let (mut first, mut second) = ((zero, zero), (zero, zero));
        let square = {
            #[inline(always)]
            |d: i16x16<_>| {
                d.pairwise_dot_product(d)
                    .cast_unsigned()
                    .pairwise_widening_add()
            }
        };
        for y in 0..h {
            let at = y * stride;
            let load = {
                #[inline(always)]
                |s: &[T]| crate::kernels::load_last16(simd, &s[at..at + w]).cast_signed()
            };
            let row = load(samples);
            let d = original.map_or(row, |s| load(s) - row);
            cols += row;
            noise += d;
            power = crate::kernels::add_products(power, d, d);
            vertical = crate::kernels::add_products(
                vertical,
                row,
                i16x16::splat(simd, (2 * y + 1) as i16 - h as i16),
            );
            let x = (d.rotate_elements_left::<1>() + d.rotate_elements_right::<1>() - (d + d))
                & interior;
            dh += square(x);
            if y >= 2 {
                dv += square(first.0 + d - (second.0 + second.0));
                lap += square(first.1 + x - (second.1 + second.1));
            }
            first = second;
            second = (d, x);
        }
        let total = {
            #[inline(always)]
            |v: i16x16<_>| f64::from(v.pairwise_widening_add().reduce_sum())
        };
        (
            [
                total(cols),
                f64::from(cols.pairwise_dot_product(dx).reduce_sum()),
                f64::from(vertical.reduce_sum()),
            ],
            [total(noise), f64::from(power.reduce_sum())],
            [
                lap.reduce_sum() as f64,
                dh.reduce_sum() as f64,
                dv.reduce_sum() as f64,
            ],
        )
    };
    let count = (w * h) as f64;
    let moment = |side: usize| count * (side * side - 1) as f64 / 12.0;
    let lap = (lap_e / ((w - 2) * (h - 2)) as f64).sqrt() / 6.0;
    let dh = (dh_e / ((h * (w - 2)) as f64 * 6.0)).sqrt();
    let dv = (dv_e / (((h - 2) * w) as f64 * 6.0)).sqrt();
    let aniso = if dh > 0.0 && dv > 0.0 {
        (dh / dv).ln()
    } else {
        0.0
    };
    BlockStats {
        mean: sum / count,
        slope: [(sx * 0.5) / moment(w), (sy * 0.5) / moment(h)],
        noise_mean: signal / count,
        noise_energy: energy - signal * signal / count,
        lap,
        aniso,
    }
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
    backend: SimdBackend,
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
    for (plane, src) in planes.into_iter().take(count).enumerate() {
        let (block, luma) = match noises.first() {
            Some(luma) => (
                (BLOCK >> sub.0, BLOCK >> sub.1),
                Some(luma.blocks.as_slice()),
            ),
            None => ((BLOCK, BLOCK), None),
        };
        let mode = original.map_or(Detrend::Plane, |src| Detrend::Difference(src[plane].0));
        noises.push(plane_noise(backend, src, block, grid, unit, luma, mode));
    }
    Ok(noises)
}

#[derive(Clone, Copy)]
enum Detrend<'a, T> {
    Plane,
    Difference(&'a [T]),
    Mean,
}

/// Fit a plane for the decoded samples. The noise is either its fitting
/// error, the original minus those samples, or a centered calibration signal.
fn plane_noise<T: ReconSample>(
    backend: SimdBackend,
    (samples, width): (&[T], usize),
    block: (usize, usize),
    grid: (usize, usize),
    unit: f64,
    luma: Option<&[Block]>,
    mode: Detrend<'_, T>,
) -> PlaneNoise {
    use fearless_simd::{Bytes as _, Simd as _, SimdBase as _, f64x4};
    let (w, h) = block;
    let (cols, rows) = grid;
    let (cx, cy) = ((w - 1) as f64 / 2.0, (h - 1) as f64 / 2.0);
    let count = (w * h) as f64;
    let fit = matches!(mode, Detrend::Plane);
    let dof = count - if fit { 3.0 } else { 1.0 };
    let mut residual = vec![0.0f32; samples.len()];
    let mut blocks = Vec::with_capacity(cols * rows);
    let original = match mode {
        Detrend::Difference(s) => Some(s),
        _ => None,
    };
    let mut denoised = original.map(|_| Vec::with_capacity(cols * rows));
    crate::kernels::encode_simd!(Some(backend), simd => {
        for top in (0..rows).map(|row| row * h) {
            for left in (0..cols).map(|col| col * w) {
                let base = top * width + left;
                let stats = block_stats(
                    simd,
                    &samples[base..],
                    original.map(|s| &s[base..]),
                    width,
                    block,
                );
                let [sx, sy] = stats.slope;
                let dx = core::array::from_fn::<_, 4, _>(|i| {
                    f64x4::load_array(
                        simd,
                        core::array::from_fn(|j| sx * ((i * 4 + j) as f64 - cx)),
                    )
                });
                let mut energy = 0.0;
                for y in 0..h {
                    let dy = sy * (y as f64 - cy);
                    for x in (0..w).step_by(8) {
                        let at = base + y * width + x;
                        let load = {
                            #[inline(always)]
                            |s: &[T]| {
                                let words = crate::kernels::load_as_u32(simd, &s[at..]);
                                let (lo, hi) =
                                    simd.widen_f32x8(simd.cvt_f32_i32x8(words.bitcast()));
                                [lo, hi]
                            }
                        };
                        let values = load(samples);
                        let source = original.map(load);
                        let [lo, hi] = [0, 1].map(|i| {
                            let v = values[i];
                            if matches!(mode, Detrend::Mean) {
                                return v - stats.noise_mean;
                            }
                            let error = v - stats.mean - dx[x / 4 + i] - dy;
                            for square in (error * error).to_array() {
                                energy += square;
                            }
                            source.map_or(error, |s| s[i] - v - stats.noise_mean)
                        });
                        simd.narrow_f64x4(lo, hi)
                            .store_slice(&mut residual[at..at + 8]);
                    }
                }
                let mut block_dof = dof;
                if fit && w >= 16 && h >= 16 && energy > 0.0 && count > 6.0 {
                    let (e2, detrended) =
                        detrend_quadratic_block(&mut residual[base..], width, (w, h), energy);
                    if detrended {
                        energy = e2;
                        block_dof = count - 6.0;
                    }
                }
                if let Some(sigmas) = &mut denoised {
                    let (sobel, aniso) = denoised_edge_stats(&samples[base..], width, (w, h));
                    sigmas.push((
                        (energy / (count - 3.0).max(1.0)).sqrt(),
                        sobel,
                        aniso,
                    ));
                }
                if !fit {
                    energy = stats.noise_energy;
                }
                blocks.push(Block {
                    mean: stats.mean / unit,
                    sigma: (energy / block_dof).sqrt(),
                    lap: stats.lap,
                    aniso: stats.aniso,
                    flat: false,
                });
            }
        }
    });
    let lap_n = ((w - 2) * (h - 2)) as f64;
    let eligible = denoised.map(|v| denoised_flat_mask(&v, unit));
    mark_flat(&mut blocks, dof, lap_n, luma, eligible.as_deref());
    normalize_flat_residuals(&mut residual, &blocks, width, block, cols);
    PlaneNoise {
        width,
        block,
        cols,
        blocks,
        residual,
    }
}

/// Applies orthogonal 2nd-order polynomial detrending on 1st-order block residuals
/// when quadratic curvature explains more than 25% of residual energy.
fn detrend_quadratic_block(
    residual: &mut [f32],
    width: usize,
    (w, h): (usize, usize),
    energy1: f64,
) -> (f64, bool) {
    let (cx, cy) = ((w - 1) as f64 / 2.0, (h - 1) as f64 / 2.0);
    let mu_xx = (w * w - 1) as f64 / 12.0;
    let mu_yy = (h * h - 1) as f64 / 12.0;
    let mut sum_xx = 0.0;
    let mut sum_yy = 0.0;
    let mut sum_xy = 0.0;
    let mut norm_x2 = 0.0;
    let mut norm_y2 = 0.0;
    let mut norm_xx = 0.0;
    let mut norm_yy = 0.0;
    for x in 0..w {
        let xc = x as f64 - cx;
        let px = xc * xc - mu_xx;
        norm_x2 += xc * xc;
        norm_xx += px * px;
    }
    for y in 0..h {
        let yc = y as f64 - cy;
        let py = yc * yc - mu_yy;
        norm_y2 += yc * yc;
        norm_yy += py * py;
    }
    norm_xx *= h as f64;
    norm_yy *= w as f64;
    let norm_xy = norm_x2 * norm_y2;
    if norm_xx <= 0.0 || norm_yy <= 0.0 || norm_xy <= 0.0 {
        return (energy1, false);
    }
    for y in 0..h {
        let yc = y as f64 - cy;
        let py = yc * yc - mu_yy;
        let row = &residual[y * width..y * width + w];
        for (x, &r) in row.iter().enumerate() {
            let xc = x as f64 - cx;
            let r = f64::from(r);
            sum_xx += r * (xc * xc - mu_xx);
            sum_yy += r * py;
            sum_xy += r * xc * yc;
        }
    }
    let (qxx, qyy, qxy) = (sum_xx / norm_xx, sum_yy / norm_yy, sum_xy / norm_xy);
    let energy_q = qxx * sum_xx + qyy * sum_yy + qxy * sum_xy;
    if energy_q <= 0.25 * energy1 {
        return (energy1, false);
    }
    for y in 0..h {
        let yc = y as f64 - cy;
        let py = yc * yc - mu_yy;
        let row = &mut residual[y * width..y * width + w];
        for (x, r) in row.iter_mut().enumerate() {
            let xc = x as f64 - cx;
            let quad = qxx * (xc * xc - mu_xx) + qyy * py + qxy * xc * yc;
            *r = (f64::from(*r) - quad) as f32;
        }
    }
    ((energy1 - energy_q).max(0.0), true)
}

/// Computes interior 3x3 Sobel RMS and directional gradient log-ratio for
/// denoised block edge masking in `from_residual` mode.
fn denoised_edge_stats<T: ReconSample>(
    samples: &[T],
    width: usize,
    (w, h): (usize, usize),
) -> (f64, f64) {
    if w < 3 || h < 3 {
        return (0.0, 0.0);
    }
    let mut gx2 = 0.0f64;
    let mut gy2 = 0.0f64;
    let mut count = 0usize;
    for y in 1..h - 1 {
        let r0 = (y - 1) * width;
        let r1 = y * width;
        let r2 = (y + 1) * width;
        for x in 1..w - 1 {
            let s = |row: usize, dx: isize| {
                f64::from(samples[(row as isize + x as isize + dx) as usize].to_u16())
            };
            let gx =
                (s(r0, 1) + 2.0 * s(r1, 1) + s(r2, 1)) - (s(r0, -1) + 2.0 * s(r1, -1) + s(r2, -1));
            let gy =
                (s(r2, -1) + 2.0 * s(r2, 0) + s(r2, 1)) - (s(r0, -1) + 2.0 * s(r0, 0) + s(r0, 1));
            gx2 += gx * gx;
            gy2 += gy * gy;
            count += 1;
        }
    }
    let n = count.max(1) as f64;
    let sobel = ((gx2 + gy2) / n).sqrt() / 8.0;
    let aniso = if gx2 > 0.0 && gy2 > 0.0 {
        ((gx2 / gy2).sqrt()).ln().abs()
    } else if gx2 > 0.0 || gy2 > 0.0 {
        MAX_NOISE_ANISO + 1.0
    } else {
        0.0
    };
    (sobel, aniso)
}

/// Marks blocks whose denoised plane-fit deviation stays within
/// `max(DENOISED_FLAT_FLOOR * unit, DENOISED_FLAT_SPAN * anchor_median)`
/// and excludes high-Sobel or strongly anisotropic denoised edge blocks.
fn denoised_flat_mask(stats: &[(f64, f64, f64)], unit: f64) -> Vec<bool> {
    if stats.is_empty() {
        return Vec::new();
    }
    let mut sorted: Vec<f64> = stats.iter().map(|s| s.0).collect();
    sorted.sort_by(f64::total_cmp);
    let anchor_len = (sorted.len() / ANCHOR_DIVISOR)
        .max(MIN_BLOCKS)
        .min(sorted.len());
    let floor = sorted[anchor_len / 2];
    let limit = (DENOISED_FLAT_FLOOR * unit).max(DENOISED_FLAT_SPAN * floor);
    let sobel_limit = (6.0 * DENOISED_FLAT_FLOOR * unit).max(4.0 * limit);
    let strict: Vec<bool> = stats
        .iter()
        .map(|&(sigma, sobel, aniso)| {
            sigma <= limit
                && sobel <= sobel_limit
                && (aniso <= MAX_NOISE_ANISO || sobel <= 2.0 * DENOISED_FLAT_FLOOR * unit)
        })
        .collect();
    if strict.iter().filter(|&&ok| ok).count() >= MIN_BLOCKS {
        return strict;
    }
    stats.iter().map(|&(sigma, _, _)| sigma <= limit).collect()
}

/// Sorts `scored` by its first field, lowest first; ties keep their order.
fn sort_by_score(scored: &mut [(f64, usize)]) {
    scored.sort_by(|a, b| a.0.total_cmp(&b.0));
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
    let mut nonzero: Vec<(f64, usize)> = blocks
        .iter()
        .enumerate()
        .filter(|&(index, block)| allowed(index) && block.lap > 0.0 && block.sigma > 0.0)
        .map(|(index, block)| {
            let score = freedom * block.sigma.ln() + lap_n * block.lap.ln();
            (score, index)
        })
        .collect();
    if nonzero.is_empty() {
        for (index, block) in blocks.iter_mut().enumerate() {
            block.flat = allowed(index) && block.sigma == 0.0;
        }
        return;
    }
    sort_by_score(&mut nonzero);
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
            .map(|&(_, i)| blocks[i].sigma / blocks[i].lap)
            .collect(),
    )
    .clamp(1.0, MAX_NOISE_RATIO);
    let lap_floor = median(anchor.iter().map(|&(_, i)| blocks[i].lap).collect());
    let aniso_base = median(anchor.iter().map(|&(_, i)| blocks[i].aniso).collect())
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

/// Median of a non-empty mutable slice.
fn median_f64(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

/// The `(point value, RMS deviation)` of each intensity bin of the
/// `(index, deviation)` blocks after MAD outlier rejection; the value is the
/// mean index of the kept blocks. Sparse bins below [`MIN_BIN_BLOCKS`] are
/// dropped when another bin meets it.
fn bin_noise(blocks: impl Iterator<Item = (f64, f64)>) -> Vec<(u8, f64)> {
    let mut bins: [Vec<(f64, f64)>; BINS] = core::array::from_fn(|_| Vec::new());
    for (index, sigma) in blocks {
        bins[bin(index)].push((index, sigma));
    }
    let min_count = if bins.iter().any(|b| b.len() >= MIN_BIN_BLOCKS) {
        MIN_BIN_BLOCKS
    } else {
        1
    };
    let mut out = Vec::new();
    for entries in bins {
        if entries.len() < min_count {
            continue;
        }
        let nonzero: Vec<(f64, f64)> = entries.iter().copied().filter(|&(_, s)| s > 0.0).collect();
        let active = if nonzero.len() >= MIN_BIN_BLOCKS {
            nonzero
        } else {
            entries
        };
        let kept = if active.len() >= 5 {
            let mut sigmas: Vec<f64> = active.iter().map(|&(_, s)| s).collect();
            let med = median_f64(&mut sigmas);
            let mut devs: Vec<f64> = sigmas.iter().map(|&s| (s - med).abs()).collect();
            let spread = (median_f64(&mut devs) * 1.4826).max(0.15 * med);
            let lo = if med > 0.0 { 0.25 * med } else { 0.0 };
            let hi = med + 2.5 * spread;
            let inliers: Vec<(f64, f64)> = active
                .iter()
                .copied()
                .filter(|&(_, s)| (lo..=hi).contains(&s))
                .collect();
            if inliers.len() >= min_count {
                inliers
            } else {
                active
            }
        } else {
            active
        };
        let count = kept.len() as f64;
        let (index_sum, energy) = kept
            .iter()
            .fold((0.0, 0.0), |(i, e), &(idx, s)| (i + idx, e + s * s));
        out.push((
            (index_sum / count).clamp(0.0, 255.0) as u8,
            (energy / count).sqrt(),
        ));
    }
    out
}

/// Solves the weighted linear system `sigma ~ u * luma + v * chroma + c`.
fn weighted_chroma_fit(blocks: &[(f64, f64, f64)], weights: &[f64]) -> Option<[f64; 3]> {
    let mut normal = vec![0.0; 9];
    let mut rhs = vec![0.0; 3];
    for (&(luma, chroma, sigma), &w) in blocks.iter().zip(weights) {
        let row = [luma, chroma, 1.0];
        for (i, a) in row.iter().enumerate() {
            rhs[i] += w * a * sigma;
            for (j, b) in row.iter().enumerate() {
                normal[i * 3 + j] += w * a * b;
            }
        }
    }
    ar::solve(normal, rhs).map(|s| [s[0], s[1], s[2]])
}

/// The `(cb_mult, cb_luma_mult, cb_offset)` whose § 7.21.7.5 index spans the
/// 8-bit range along the Huber-weighted least-squares direction of the chroma
/// deviation of the `(luma, chroma, deviation)` blocks; [`CHROMA_INDEX`] when
/// that direction varies by less than [`INDEX_VARIATION`] of the mean
/// deviation or explains less than [`INDEX_EXPLAINED`] of its variance.
fn chroma_index(blocks: &[(f64, f64, f64)]) -> (u8, u8, u16) {
    let mut weights = vec![1.0; blocks.len()];
    let (mut slopes, can_irls) = match weighted_chroma_fit(blocks, &weights) {
        Some(s) => (s, blocks.len() >= 6),
        None => match single_predictor_fit(blocks) {
            Some(s) => (s, false),
            None => return CHROMA_INDEX,
        },
    };
    if can_irls {
        let mut abs_res = vec![0.0; blocks.len()];
        for _ in 0..2 {
            for (dst, &(luma, chroma, sigma)) in abs_res.iter_mut().zip(blocks) {
                *dst = (sigma - slopes[0] * luma - slopes[1] * chroma - slopes[2]).abs();
            }
            let mad = median_f64(&mut abs_res.clone()) * 1.4826;
            if mad <= 1e-9 {
                break;
            }
            let delta = 1.345 * mad;
            for (w, &r) in weights.iter_mut().zip(&abs_res) {
                *w = if r <= delta {
                    1.0
                } else {
                    let t = delta / r;
                    t * t
                };
            }
            if let Some(refined) = weighted_chroma_fit(blocks, &weights) {
                slopes = refined;
            } else {
                break;
            }
        }
    }
    let (u, v) = (slopes[0], slopes[1]);
    let span = |values: &mut dyn Iterator<Item = f64>| {
        let (low, high) = values.fold((f64::MAX, f64::MIN), |(low, high), x| {
            (low.min(x), high.max(x))
        });
        high - low
    };
    let w_sum: f64 = weights.iter().sum::<f64>().max(f64::EPSILON);
    let mean = blocks
        .iter()
        .zip(&weights)
        .map(|(block, &w)| w * block.2)
        .sum::<f64>()
        / w_sum;
    let luma_span = span(&mut blocks.iter().map(|block| block.0));
    let chroma_span = span(&mut blocks.iter().map(|block| block.1));
    let (mut total, mut unexplained) = (0.0, 0.0);
    for (&(luma, chroma, sigma), &w) in blocks.iter().zip(&weights) {
        let error = sigma - u * luma - v * chroma - slopes[2];
        total += w * (sigma - mean) * (sigma - mean);
        unexplained += w * error * error;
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
