// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The autoregressive filter of a film grain model (§ 7.21.7.3).
//!
//! The normalized noise of the flat blocks is a unit-variance version of the
//! § 7.21.7.3 grain template, so its least-squares prediction from the causal
//! neighbours gives the filter. The chroma luma tap predicts from the mean of
//! the co-located normalized luma noise; § 7.21.7.3 applies it to the luma
//! template, so the coded tap is the fitted one times the ratio of the chroma
//! and luma template deviations. A § 7.21.7 synthesis on a flat frame
//! measures those deviations.

use fearless_simd::{
    Simd, SimdBase as _, SimdCombine as _, SimdInt as _, SimdSplit as _, SimdWiden as _, f32x4,
    f32x8, f64x8, u16x32, u32x16,
};
use splot_core::headers::film_grain::{FilmGrainModel, FilmGrainScalingPoint};
use splot_core::simd::SimdBackend;
use splot_recon::{
    BitDepth, DecodedFrame, DecodedFrameInfo, FramePlaneSamples, FramePlanes, OutputIndex,
    PixelFormat, Plane, PlaneRect, PlaneSize, ReconSample, apply_film_grain_into_with,
};

use super::{BLOCK, Detrend, PlaneNoise, plane_noise};
use crate::error::{Result, coding};
use crate::frame::visible_planes;

/// The largest `ar_coeff_lag`.
const MAX_LAG: usize = 3;
/// Causal neighbours of a lag-3 filter.
pub(super) const TAPS: usize = 2 * MAX_LAG * (MAX_LAG + 1);
/// Normal-equation terms: the taps, the luma tap and the predicted sample.
const TERMS: usize = TAPS + 2;
/// Prediction error, as a fraction of the noise variance, that an outer
/// ring of taps must remove to stay in the filter: above the up to about 1%
/// that the plane fit of an 8x8 chroma block induces in white noise.
const RING_GAIN: f64 = 0.02;
/// Fitted samples that each coefficient of a filter needs.
const SAMPLES_PER_TAP: usize = 32;
/// Template deviations within the grain range: a larger template takes a
/// higher `grain_scale_shift`, so that at most about 0.3% of it clips.
const CLIP_SIGMAS: f64 = 3.0;
/// Luma side of the flat calibration frame.
const CALIBRATION_SIZE: usize = 256;
/// Luma side of the fast calibration frame (`film_grain_update && preset >= 4`).
const CALIBRATION_SIZE_FAST: usize = 128;
/// Scaling of the calibration points: the noise stays far from the sample
/// range and far above the rounding step.
const CALIBRATION_SCALING: u32 = 64;
/// `grain_seed` of the calibration synthesis.
const CALIBRATION_SEED: u16 = 0x2b67;
/// Luma side of the grain blocks of the calibration synthesis
/// (`film_grain_block_size = 1`); its fits keep their taps in one block.
const CALIBRATION_TILE: usize = 32;
/// Bias-correction rounds of the taps.
const CORRECTIONS: usize = 2;
/// Bias-correction rounds for fast calibration.
const CORRECTIONS_FAST: usize = 1;

/// Cached flat mid-grey calibration frames reused across grain estimates.
#[derive(Clone, Debug, Default)]
pub(crate) struct CalibrationCache {
    eight: Option<(usize, PixelFormat, std::sync::Arc<DecodedFrame<u8>>)>,
    ten: Option<(
        usize,
        PixelFormat,
        BitDepth,
        std::sync::Arc<DecodedFrame<u16>>,
    )>,
}

impl CalibrationCache {
    pub(super) fn get_eight(
        &mut self,
        backend: SimdBackend,
        format: PixelFormat,
        side: usize,
    ) -> Result<std::sync::Arc<DecodedFrame<u8>>> {
        if let Some((cached_side, cached_fmt, ref frame)) = self.eight
            && cached_side == side
            && cached_fmt == format
        {
            return Ok(std::sync::Arc::clone(frame));
        }
        let frame = std::sync::Arc::new(flat_frame::<u8>(backend, format, BitDepth::Eight, side)?);
        self.eight = Some((side, format, std::sync::Arc::clone(&frame)));
        Ok(frame)
    }

    pub(super) fn get_ten(
        &mut self,
        backend: SimdBackend,
        format: PixelFormat,
        bit_depth: BitDepth,
        side: usize,
    ) -> Result<std::sync::Arc<DecodedFrame<u16>>> {
        if let Some((cached_side, cached_fmt, cached_bd, ref frame)) = self.ten
            && cached_side == side
            && cached_fmt == format
            && cached_bd == bit_depth
        {
            return Ok(std::sync::Arc::clone(frame));
        }
        let frame = std::sync::Arc::new(flat_frame::<u16>(backend, format, bit_depth, side)?);
        self.ten = Some((side, format, bit_depth, std::sync::Arc::clone(&frame)));
        Ok(frame)
    }
}

pub(super) fn calibration_side(fast: bool) -> usize {
    if fast {
        CALIBRATION_SIZE_FAST
    } else {
        CALIBRATION_SIZE
    }
}

/// A fitted filter: the lag, the taps of each plane in § 7.21.7.3 order for
/// that lag, the luma tap of each chroma plane on the normalized noise, and
/// the noisy planes and chroma subsampling of the fit.
pub(super) struct ArFit {
    pub(super) lag: u8,
    taps: [Vec<f64>; 3],
    luma: [f64; 3],
    noisy: [bool; 3],
    sub: (usize, usize),
}

/// The `(row, column)` offsets of the lag-3 taps in § 7.21.7.3 order; the
/// taps of a lower lag keep that order.
fn offsets() -> impl Iterator<Item = (usize, usize)> {
    (0..=MAX_LAG)
        .flat_map(|row| (0..=2 * MAX_LAG).map(move |col| (row, col)))
        .take(TAPS)
}

/// The tap indices of lag `lag`, and the luma tap when `luma`.
pub(super) fn tap_set(lag: usize, luma: bool) -> Vec<usize> {
    offsets()
        .enumerate()
        .filter(|&(_, (row, col))| row + lag >= MAX_LAG && col.abs_diff(MAX_LAG) <= lag)
        .map(|(index, _)| index)
        .chain(luma.then_some(TAPS))
        .collect()
}

/// The 26 terms end on a vector boundary. The upper triangle needs
/// 2, 10, 18 and 26 rows for its four groups of eight columns.
const COLUMN_START: [usize; 4] = [0, 2, 12, 30];
const PADDED: usize = 32;
const PAD: usize = PADDED - TERMS;

/// The accumulated outer products of the terms over the fitted samples.
struct Normal {
    sums: Vec<[f64; 8]>,
    count: usize,
}

impl Normal {
    fn at(&self, i: usize, j: usize) -> f64 {
        let col = i.max(j) + PAD;
        self.sums[COLUMN_START[col / 8] + i.min(j)][col % 8]
    }

    /// The coefficients and the relative prediction error of the terms `set`.
    fn solve(&self, set: &[usize]) -> Option<(Vec<f64>, f64)> {
        let target = TERMS - 1;
        let energy = self.at(target, target);
        if energy <= 0.0 || self.count < SAMPLES_PER_TAP * set.len().max(1) {
            return None;
        }
        let k = set.len();
        let mut matrix: Vec<f64> = set
            .iter()
            .flat_map(|&i| set.iter().map(move |&j| self.at(i, j)))
            .collect();
        let avg_diag = (0..k).map(|i| matrix[i * k + i]).sum::<f64>() / k.max(1) as f64;
        let ridge = 1e-4 * avg_diag;
        for i in 0..k {
            matrix[i * k + i] += ridge;
        }
        let rhs: Vec<f64> = set.iter().map(|&i| self.at(i, target)).collect();
        let coeffs = solve(matrix, rhs.clone())?;
        let explained: f64 = coeffs.iter().zip(&rhs).map(|(a, b)| a * b).sum();
        Some((coeffs, (energy - explained).max(0.0) / energy))
    }
}

/// The normal equations of the normalized noise of `plane` at each sample
/// whose taps all lie in flat blocks, and in one `tile` when given, with the
/// mean of the co-located normalized `luma` noise of subsampling `sub` as
/// the luma tap.
fn normal_equations(
    backend: SimdBackend,
    plane: &PlaneNoise,
    luma: Option<&PlaneNoise>,
    sub: (usize, usize),
    tile: Option<(usize, usize)>,
) -> Normal {
    #[cfg(target_arch = "x86_64")]
    if let Some(simd) = backend.avx512_token() {
        return simd.vectorize(
            #[inline(always)]
            || gather_terms(simd, plane, luma, sub, tile),
        );
    }
    crate::kernels::encode_simd!(Some(backend),simd => gather_terms(simd, plane, luma, sub, tile))
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn gather_terms<S: Simd>(
    simd: S,
    plane: &PlaneNoise,
    luma: Option<&PlaneNoise>,
    sub: (usize, usize),
    tile: Option<(usize, usize)>,
) -> Normal {
    let width = plane.width;
    let height = plane.residual.len() / width.max(1);
    let mut sums = vec![[0.0; 8]; COLUMN_START[3] + TERMS];
    let mut batch = [[0.0; PADDED]; 4];
    let mut used = 0;
    let mut count = 0;
    if !plane.blocks.iter().any(|b| b.flat) {
        return Normal { sums, count };
    }
    for y in MAX_LAG..height {
        for x in MAX_LAG..width.saturating_sub(MAX_LAG) {
            let corners = [
                (x - MAX_LAG, y - MAX_LAG),
                (x + MAX_LAG, y - MAX_LAG),
                (x - MAX_LAG, y),
                (x + MAX_LAG, y),
            ];
            let one_tile = tile.is_none_or(|(w, h)| {
                (x - MAX_LAG) / w == (x + MAX_LAG) / w && (y - MAX_LAG) / h == y / h
            });
            if !one_tile || !corners.iter().all(|&(x, y)| plane.flat_at(x, y)) {
                continue;
            }
            let luma_term = match luma {
                Some(luma) => {
                    let (lx, ly) = (x << sub.0, y << sub.1);
                    if !luma.flat_at(lx, ly) {
                        continue;
                    }
                    let base = ly * luma.width + lx;
                    let tap = |pos: usize| luma.residual[base + pos];
                    let (dx, dy) = (sub.0, sub.1 * luma.width);
                    let cells = f32x4::load_array(simd, [tap(0), tap(dx), tap(dy), tap(dy + dx)]);
                    let (lo, hi) = simd.widen_f32x4(cells);
                    let [a, b, c, d] = lo.combine(hi).to_array();
                    match sub {
                        (1, 1) => (a + b + c + d) * 0.25,
                        (1, 0) => (a + b) * 0.5,
                        (0, 1) => (a + c) * 0.5,
                        _ => a,
                    }
                }
                None => 0.0,
            };
            let terms = &mut batch[used];
            let mut taps = [0.0f32; TAPS];
            for dy in 0..=MAX_LAG {
                let base = (y + dy - MAX_LAG) * width + x - MAX_LAG;
                let n = if dy == MAX_LAG {
                    MAX_LAG
                } else {
                    2 * MAX_LAG + 1
                };
                taps[dy * (2 * MAX_LAG + 1)..][..n].copy_from_slice(&plane.residual[base..][..n]);
            }
            for (a, o) in taps
                .as_chunks::<8>()
                .0
                .iter()
                .zip(terms[PAD..].as_chunks_mut::<8>().0)
            {
                let (low, high) = simd.widen_f32x8(f32x8::load_array_ref(simd, a));
                low.combine(high).store_array(o);
            }
            terms[PADDED - 2] = luma_term;
            terms[PADDED - 1] = f64::from(plane.residual[y * width + x]);
            used += 1;
            if used == batch.len() {
                accumulate_terms(simd, &batch, &mut sums);
                used = 0;
            }
            count += 1;
        }
    }
    for values in &batch[..used] {
        accumulate_terms(simd, core::array::from_ref(values), &mut sums);
    }
    Normal { sums, count }
}

/// Lanes span columns. Each sum receives separate products in sample order.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn accumulate_terms<S: Simd, const N: usize>(
    simd: S,
    batch: &[[f64; PADDED]; N],
    sums: &mut [[f64; 8]],
) {
    for (k, &first) in COLUMN_START.iter().enumerate() {
        let rows = &mut sums[first..][..(k + 1) * 8 - PAD];
        let vectors: [_; N] = splot_core::simd::lanes_from_fn(
            #[inline(always)]
            |i| f64x8::load_array_ref(simd, &batch[i].as_chunks::<8>().0[k]),
        );
        for (i, row) in rows.iter_mut().enumerate() {
            let mut acc = f64x8::load_array_ref(simd, row);
            for j in 0..N {
                acc += vectors[j] * batch[j][i + PAD];
            }
            acc.store_array(row);
        }
    }
}

/// The normal equations of each `noisy` plane; chroma takes the luma tap
/// when luma is noisy, and a `tile` of luma size keeps the taps in one tile.
fn normals(
    backend: SimdBackend,
    planes: &[PlaneNoise],
    noisy: [bool; 3],
    sub: (usize, usize),
    tile: Option<usize>,
) -> Vec<Option<Normal>> {
    let luma = planes.first().filter(|_| noisy[0]);
    planes
        .iter()
        .enumerate()
        .map(|(index, plane)| {
            let sub = if index > 0 { sub } else { (0, 0) };
            noisy[index].then(|| {
                let tile = tile.map(|side| (side >> sub.0, side >> sub.1));
                normal_equations(backend, plane, luma.filter(|_| index > 0), sub, tile)
            })
        })
        .collect()
}

/// The taps and luma taps of lag `lag` that `normals` give; zeros for a
/// plane without equations or with too few samples.
fn taps_at(normals: &[Option<Normal>], lag: usize, with_luma: bool) -> ([Vec<f64>; 3], [f64; 3]) {
    let mut taps: [Vec<f64>; 3] = Default::default();
    let mut luma_taps = [0.0; 3];
    let own = 2 * lag * (lag + 1);
    for (index, normal) in normals.iter().enumerate() {
        let set = tap_set(lag, with_luma && index > 0);
        let coeffs = normal
            .as_ref()
            .and_then(|normal| normal.solve(&set))
            .map_or_else(|| vec![0.0; set.len()], |(coeffs, _)| coeffs);
        taps[index] = coeffs[..own].to_vec();
        luma_taps[index] = coeffs.get(own).copied().unwrap_or(0.0);
    }
    (taps, luma_taps)
}

/// The filter of the `noisy` planes: per plane, the lowest lag whose final
/// prediction error `error * (n + k) / (n - k)` of `k` taps on `n` samples
/// is within [`RING_GAIN`] of the best lag that the sample count allows;
/// the model lag is the largest of them.
pub(super) fn fit(
    backend: SimdBackend,
    planes: &[PlaneNoise],
    noisy: [bool; 3],
    sub: (usize, usize),
) -> ArFit {
    let normals = normals(backend, planes, noisy, sub, None);
    let lag = normals
        .iter()
        .enumerate()
        .filter_map(|(index, normal)| {
            let normal = normal.as_ref()?;
            let errors: [Option<f64>; MAX_LAG + 1] = core::array::from_fn(|lag| {
                let set = tap_set(lag, index > 0 && noisy[0]);
                let (count, taps) = (normal.count as f64, set.len() as f64);
                let error = if set.is_empty() {
                    Some(1.0)
                } else {
                    normal.solve(&set).map(|(_, error)| error)
                };
                let bic = 1.0 + taps * count.ln() / count.max(1.0);
                error.map(|error| error * bic)
            });
            let best = errors.iter().flatten().copied().reduce(f64::min)?;
            errors
                .iter()
                .position(|error| error.is_some_and(|error| error <= best + RING_GAIN))
        })
        .max()
        .unwrap_or(0);
    let (taps, luma) = taps_at(&normals, lag, noisy[0]);
    ArFit {
        lag: lag as u8,
        taps,
        luma,
        noisy,
        sub,
    }
}

/// Damps a causal 2D AR filter until its § 7.21.7.3 impulse response decays
/// cleanly with bounded amplification, preventing IIR blowups and clipping.
pub(super) fn stabilize_taps(taps: &mut [f64], lag: usize) {
    const GRID: usize = 24;
    if lag == 0 || taps.is_empty() {
        return;
    }
    let pairs: Vec<(isize, isize)> = offsets()
        .filter(|&(row, col)| row + lag >= MAX_LAG && col.abs_diff(MAX_LAG) <= lag)
        .map(|(row, col)| {
            (
                row as isize - MAX_LAG as isize,
                col as isize - MAX_LAG as isize,
            )
        })
        .collect();
    for _ in 0..16 {
        let mut h = [[0.0f64; GRID + 2 * MAX_LAG]; GRID + MAX_LAG];
        h[MAX_LAG][MAX_LAG] = 1.0;
        let mut energy = 0.0f64;
        let mut edge_max = 0.0f64;
        for y in MAX_LAG..MAX_LAG + GRID {
            for x in MAX_LAG..MAX_LAG + GRID {
                let mut v = h[y][x];
                for (&a, &(dy, dx)) in taps.iter().zip(&pairs) {
                    v += a * h[(y as isize + dy) as usize][(x as isize + dx) as usize];
                }
                h[y][x] = v;
                energy += v * v;
                if y == MAX_LAG + GRID - 1 || x == MAX_LAG + GRID - 1 {
                    edge_max = edge_max.max(v.abs());
                }
            }
        }
        if energy.is_finite() && energy <= 25.0 && edge_max <= 0.25 {
            return;
        }
        for tap in taps.iter_mut() {
            *tap *= 0.85;
        }
    }
}

/// Codes the filter `fit` into `model` with the largest
/// `ar_coeff_shift_minus_6` that holds every tap, and returns the noise
/// deviation, in samples, that one scaling unit gives in each plane at
/// `grain_scaling_minus_8 = 0` as the block estimator measures it.
///
/// The plane fit of the estimator removes a part of correlated noise, which
/// biases the taps towards 0. Each of [`CORRECTIONS`] rounds fits the
/// synthesized grain of the coded filter like the source and moves the taps
/// by the difference between the source fit and that fit. `grain_scale_shift`
/// rises while a template exceeds [`CLIP_SIGMAS`] deviations in the grain
/// range, and the luma taps follow the measured template deviations.
type CalibrateRun<'a> =
    &'a mut dyn FnMut(&FilmGrainModel, bool, bool) -> Result<([f64; 3], Vec<PlaneNoise>)>;

#[inline(never)]
fn calibrate_with(
    backend: SimdBackend,
    model: &mut FilmGrainModel,
    fit: &ArFit,
    (bit_depth, fast): (BitDepth, bool),
    run: CalibrateRun<'_>,
) -> Result<[f64; 3]> {
    let choose_shift = |taps: &[Vec<f64>; 3], luma: &[f64; 3], ratio: [f64; 3]| {
        let largest = taps
            .iter()
            .flatten()
            .copied()
            .chain(
                luma.iter()
                    .zip(ratio)
                    .map(|(&tap, r)| if r > 0.0 { tap * r } else { tap }),
            )
            .fold(0.0f64, |largest, tap| largest.max(tap.abs()));
        (6..=9u8)
            .rev()
            .find(|&shift| largest * f64::from(1u32 << shift) <= 127.0)
            .unwrap_or(6)
    };
    let grain_max = f64::from((128u32 << (bit_depth.bits() - 8)) - 1);
    let corrections = if fast { CORRECTIONS_FAST } else { CORRECTIONS };
    let (mut taps, mut luma) = (fit.taps.clone(), fit.luma);
    let lag = usize::from(fit.lag);
    for plane_taps in &mut taps {
        stabilize_taps(plane_taps, lag);
    }
    let mut ratio = core::array::from_fn(|i| {
        if i == 0 {
            1.0
        } else {
            (1.0 / (1.0 - fit.luma[i] * fit.luma[i]).max(0.15).sqrt()).clamp(1.0, 4.0)
        }
    });
    for round in 0..=corrections {
        let shift = choose_shift(&taps, &luma, ratio);
        model.ar_coeff_shift_minus_6 = shift - 6;
        code_taps(model, (&taps, &luma), ratio, shift);
        let (template, noise) = run(model, true, round < corrections)?;
        let mut max_dev = template.iter().fold(0.0f64, |a, &b| a.max(b));
        while CLIP_SIGMAS * max_dev * 256.0 > grain_max && model.grain_scale_shift < 3 {
            model.grain_scale_shift += 1;
            max_dev *= 0.5;
        }
        if template[0] > 0.0 {
            ratio = template.map(|deviation| {
                if deviation > 0.0 {
                    (deviation / template[0]).clamp(0.1, 4.0)
                } else {
                    0.0
                }
            });
        }
        if round < corrections {
            let tile = Some(CALIBRATION_TILE);
            let (fitted, fitted_luma) = taps_at(
                &normals(backend, &noise, fit.noisy, fit.sub, tile),
                lag,
                fit.noisy[0],
            );
            for ((taps, source), fitted) in taps.iter_mut().zip(&fit.taps).zip(&fitted) {
                for ((tap, source), fitted) in taps.iter_mut().zip(source).zip(fitted) {
                    *tap += source - fitted;
                }
                stabilize_taps(taps, lag);
            }
            for ((tap, source), fitted) in luma.iter_mut().zip(fit.luma).zip(fitted_luma) {
                *tap += source - fitted;
            }
        }
    }
    let shift = choose_shift(&taps, &luma, ratio);
    model.ar_coeff_shift_minus_6 = shift - 6;
    code_taps(model, (&taps, &luma), ratio, shift);
    let (_, noise) = run(model, false, true)?;
    Ok(measured_deviations(noise))
}

pub(super) fn calibrate<T: ReconSample>(
    backend: SimdBackend,
    model: &mut FilmGrainModel,
    fit: &ArFit,
    flat: &DecodedFrame<T>,
    (format, bit_depth, side): (PixelFormat, BitDepth, usize),
    (from_residual, fast): (bool, bool),
) -> Result<[f64; 3]> {
    calibrate_with(
        backend,
        model,
        fit,
        (bit_depth, fast),
        &mut |model, full, want_noise| {
            let planes = synthesize(backend, flat, model, full)?;
            let template = if full {
                template_deviations(backend, &planes, bit_depth)
            } else {
                [0.0; 3]
            };
            let noise = if want_noise {
                grain_noise(backend, &planes, format, bit_depth, side, from_residual)
            } else {
                Vec::new()
            };
            Ok((template, noise))
        },
    )
}

/// Codes `taps` into the AR coefficients of the planes of `model` with
/// points at `ar_coeff_shift_minus_6 + 6 = shift`; each chroma luma tap is
/// its normalized tap times the template deviation `ratio` of its plane.
fn code_taps(
    model: &mut FilmGrainModel,
    (taps, luma): (&[Vec<f64>; 3], &[f64; 3]),
    ratio: [f64; 3],
    shift: u8,
) {
    let quantize = |tap: f64| {
        (tap * f64::from(1u32 << shift))
            .round()
            .clamp(-128.0, 127.0) as i32
    };
    let luma_points = model.num_y_points > 0;
    if luma_points {
        model.ar_coeffs_y = taps[0].iter().map(|&tap| quantize(tap)).collect();
    }
    for (index, points, coeffs) in [
        (1, model.num_cb_points, &mut model.ar_coeffs_cb),
        (2, model.num_cr_points, &mut model.ar_coeffs_cr),
    ] {
        if points > 0 {
            *coeffs = taps[index].iter().map(|&tap| quantize(tap)).collect();
            if luma_points {
                coeffs.push(quantize(luma[index] * ratio[index]));
            }
        }
    }
}

/// The planes of a § 7.21.7 synthesis of `model` on a flat mid-grey frame
/// with one point of [`CALIBRATION_SCALING`] in each plane with grain.
/// `for_template` synthesizes unblended 32x32 grain blocks so the AR tap
/// fits stay inside one [`CALIBRATION_TILE`]; `false` keeps `model`'s
/// overlap and its block size when overlap is on, so the measured gain
/// reflects overlap blending without changing non-overlapped calibration.
fn synthesize<T: ReconSample>(
    backend: SimdBackend,
    flat: &DecodedFrame<T>,
    model: &FilmGrainModel,
    for_template: bool,
) -> Result<[Vec<T>; 3]> {
    let point = vec![FilmGrainScalingPoint::new(128, CALIBRATION_SCALING)];
    let mut flat_model = model.clone();
    flat_model.chroma_scaling_from_luma = false;
    flat_model.grain_scaling_minus_8 = 0;
    if for_template {
        flat_model.overlap_flag = false;
        flat_model.clip_to_restricted_range = false;
        flat_model.mc_identity = false;
        flat_model.film_grain_block_size = true;
    } else if !flat_model.overlap_flag {
        flat_model.film_grain_block_size = true;
    }
    for (on, count, points) in [
        (
            model.num_y_points > 0,
            &mut flat_model.num_y_points,
            &mut flat_model.point_y,
        ),
        (
            model.num_cb_points > 0,
            &mut flat_model.num_cb_points,
            &mut flat_model.point_cb,
        ),
        (
            model.num_cr_points > 0,
            &mut flat_model.num_cr_points,
            &mut flat_model.point_cr,
        ),
    ] {
        if on {
            (*count, *points) = (1, point.clone());
        }
    }
    Ok(visible_planes(&apply_with_backend(
        backend,
        flat,
        &flat_model,
        CALIBRATION_SEED,
    )?))
}

/// `frame` with the § 7.21.7 grain of `model` from `grain_seed`.
#[cfg(test)]
pub(crate) fn apply_film_grain<T: ReconSample>(
    frame: &DecodedFrame<T>,
    model: &FilmGrainModel,
    grain_seed: u16,
) -> Result<DecodedFrame<T>> {
    apply_with_backend(crate::test_simd_backend(), frame, model, grain_seed)
}

fn apply_with_backend<T: ReconSample>(
    backend: SimdBackend,
    frame: &DecodedFrame<T>,
    model: &FilmGrainModel,
    grain_seed: u16,
) -> Result<DecodedFrame<T>> {
    let spare = FramePlaneSamples::default();
    apply_film_grain_into_with(backend, frame, model, grain_seed, spare)
        .map_err(coding("film grain"))
}

/// The flat mid-grey frame shared by the calibration passes.
pub(super) fn flat_frame<T: ReconSample>(
    backend: SimdBackend,
    format: PixelFormat,
    bit_depth: BitDepth,
    side: usize,
) -> Result<DecodedFrame<T>> {
    let size = PlaneSize::new(side, side).map_err(coding("film grain"))?;
    let rect = PlaneRect::new(0, 0, side, side).map_err(coding("film grain"))?;
    let info = DecodedFrameInfo::new(OutputIndex::new(0), bit_depth, format, size, rect)
        .map_err(coding("film grain"))?;
    let mid = T::try_from_u16(mid(info.bit_depth())).map_err(coding("film grain"))?;
    let plane = |size: PlaneSize| {
        let rect = PlaneRect::new(0, 0, size.width(), size.height())?;
        let samples = vec![mid; size.width() * size.height()];
        Plane::from_vec(size, size.width(), rect, samples)
    };
    let luma = info.storage_luma_size();
    let chroma = info
        .pixel_format()
        .chroma_size(luma)
        .map_err(coding("film grain"))?;
    let (u, v) = match chroma {
        Some(size) => (
            Some(plane(size).map_err(coding("film grain"))?),
            Some(plane(size).map_err(coding("film grain"))?),
        ),
        None => (None, None),
    };
    let planes = FramePlanes::new(plane(luma).map_err(coding("film grain"))?, u, v);
    DecodedFrame::try_new(backend, info, planes).map_err(coding("film grain"))
}

/// The mid-grey sample of `bit_depth`.
fn mid(bit_depth: BitDepth) -> u16 {
    128 << (bit_depth.bits() - 8)
}

/// The block noise of each plane of a calibration synthesis, as the
/// estimator sees a source.
fn grain_noise<T: ReconSample>(
    backend: SimdBackend,
    planes: &[Vec<T>; 3],
    format: PixelFormat,
    bit_depth: BitDepth,
    side: usize,
    from_residual: bool,
) -> Vec<PlaneNoise> {
    let grid = (side / BLOCK, side / BLOCK);
    let unit = f64::from(1u32 << (bit_depth.bits() - 8));
    let mut noise: Vec<PlaneNoise> = Vec::with_capacity(3);
    for (index, samples) in planes
        .iter()
        .enumerate()
        .filter(|(_, samples)| !samples.is_empty())
    {
        let (sub_x, sub_y) = if index == 0 {
            (0, 0)
        } else {
            (format.subsampling_x(), format.subsampling_y())
        };
        let luma = noise.first().map(|luma| luma.blocks.as_slice());
        let block = (BLOCK >> sub_x, BLOCK >> sub_y);
        let mode = if from_residual {
            Detrend::Mean
        } else {
            Detrend::Plane
        };
        let src = (samples.as_slice(), side >> sub_x);
        noise.push(plane_noise(backend, src, block, grid, unit, luma, mode));
    }
    noise
}

/// The sample deviation per scaling unit of each plane of a calibration synthesis.
fn template_deviations<T: ReconSample>(
    backend: SimdBackend,
    planes: &[Vec<T>; 3],
    bit_depth: BitDepth,
) -> [f64; 3] {
    #[cfg(target_arch = "x86_64")]
    if let Some(simd) = backend.avx512_token() {
        return simd.vectorize(
            #[inline(always)]
            || deviations(simd, planes, mid(bit_depth)),
        );
    }
    crate::kernels::encode_simd!(Some(backend), simd => deviations(simd, planes, mid(bit_depth)))
}

/// Calibration planes have 128 or 256 samples per side. Each 32-bit lane
/// sums at most 4,096 squares of deviations up to 512 before folding.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn deviations<S: Simd, T: ReconSample>(simd: S, planes: &[Vec<T>; 3], mid: u16) -> [f64; 3] {
    let mut template = [0.0; 3];
    for (deviation, samples) in template
        .iter_mut()
        .zip(planes)
        .filter(|(_, s)| !s.is_empty())
    {
        let energy = template_energy(simd, samples, mid) as f64;
        *deviation = (energy / samples.len() as f64).sqrt() / f64::from(CALIBRATION_SCALING);
    }
    template
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn template_energy<S: Simd, T: ReconSample>(simd: S, samples: &[T], mid: u16) -> u64 {
    #[cfg(target_arch = "x86_64")]
    if let Some(token) = simd.level().as_avx512()
        && let Some(bytes) = T::u8_slice(samples)
    {
        return byte_energy(token, bytes);
    }
    let grey = u16x32::splat(simd, mid);
    let load = {
        #[inline(always)]
        |a: &[T; 16], b: &[T; 16]| {
            let d = (T::lanes(simd, a).combine(T::lanes(simd, b)) - grey).cast_signed();
            simd.pairwise_dot_product_i16x32(d, d).cast_unsigned()
        }
    };
    debug_assert!(samples.len().is_multiple_of(64));
    let mut even = u32x16::splat(simd, 0);
    let mut odd = even;
    for [a, b, c, d] in samples.as_chunks::<16>().0.as_chunks::<4>().0 {
        even += load(a, b);
        odd += load(c, d);
    }
    let (lo, hi) = (even + odd).split();
    let (a, b) = (lo + hi).widen();
    (a + b).reduce_sum()
}

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    /// For bytes, d = x − 128 is the signed interpretation of x XOR 128.
    /// Two unsigned-by-signed dot products give x*d − 128*d = d².
    /// The largest plane sums to at most 65,536 × 128², which fits i32.
    #[inline(always)]
    fn byte_energy(simd: Avx512, samples: &[u8]) -> u64 {
        use core::arch::x86_64::_mm512_dpbusd_epi32;
        use fearless_simd::{SimdFrom as _, i32x16, u8x64};
        debug_assert!(samples.len().is_multiple_of(256));
        let mid = u8x64::splat(simd, 128);
        let mut products = [i32x16::splat(simd, 0); 4];
        let mut offsets = products;
        for group in samples.as_chunks::<64>().0.as_chunks::<4>().0 {
            for i in 0..4 {
                let x = u8x64::load_array_ref(simd, &group[i]);
                let d = (x ^ mid).into();
                products[i] =
                    i32x16::simd_from(simd, _mm512_dpbusd_epi32(products[i].into(), x.into(), d));
                offsets[i] =
                    i32x16::simd_from(simd, _mm512_dpbusd_epi32(offsets[i].into(), mid.into(), d));
            }
        }
        let total = |[a, b, c, d]: [i32x16<_>; 4]| a + b + c + d;
        (total(products) - total(offsets)).reduce_sum() as u64
    }
);

/// The RMS block deviation per scaling unit of each plane of a calibration
/// synthesis as the estimator measures it, whose plane fit removes a part of
/// correlated noise in the same proportion as from the source.
fn measured_deviations(noise: Vec<PlaneNoise>) -> [f64; 3] {
    let scaling = f64::from(CALIBRATION_SCALING);
    let mut measured = [0.0; 3];
    for (deviation, noise) in measured.iter_mut().zip(noise) {
        let energy: f64 = noise
            .blocks
            .iter()
            .map(|block| block.sigma * block.sigma)
            .sum();
        *deviation = (energy / noise.blocks.len().max(1) as f64).sqrt() / scaling;
    }
    measured
}

/// The solution of the `n x n` row-major system `matrix * x = rhs` by
/// Gaussian elimination with partial pivoting; `None` when it is singular.
pub(super) fn solve(mut matrix: Vec<f64>, mut rhs: Vec<f64>) -> Option<Vec<f64>> {
    let n = rhs.len();
    let scale = (0..n).map(|i| matrix[i * n + i].abs()).fold(0.0, f64::max);
    for col in 0..n {
        let pivot = (col..n).max_by(|&a, &b| {
            matrix[a * n + col]
                .abs()
                .total_cmp(&matrix[b * n + col].abs())
        })?;
        if matrix[pivot * n + col].abs() <= 1e-12 * scale.max(f64::MIN_POSITIVE) {
            return None;
        }
        for k in 0..n {
            matrix.swap(col * n + k, pivot * n + k);
        }
        rhs.swap(col, pivot);
        for row in col + 1..n {
            let factor = matrix[row * n + col] / matrix[col * n + col];
            for k in col..n {
                matrix[row * n + k] -= factor * matrix[col * n + k];
            }
            rhs[row] -= factor * rhs[col];
        }
    }
    let mut x = vec![0.0; n];
    for row in (0..n).rev() {
        let tail: f64 = (row + 1..n).map(|k| matrix[row * n + k] * x[k]).sum();
        x[row] = (rhs[row] - tail) / matrix[row * n + row];
    }
    Some(x)
}

#[test]
fn normal_sums_keep_the_sample_order() {
    let noise = |width, height| PlaneNoise {
        width,
        block: (width, height),
        cols: 1,
        blocks: vec![super::Block {
            mean: 0.0,
            sigma: 1.0,
            lap: 0.0,
            aniso: 0.0,
            flat: true,
        }],
        residual: (0..width * height)
            .map(|i| ((i * 73 % 251) as f32 - 127.0) / 53.0)
            .collect(),
    };
    for w in 7..=10 {
        let plane = noise(w, 6);
        let luma = noise(2 * w, 12);
        let actual = normal_equations(
            crate::test_simd_backend(),
            &plane,
            Some(&luma),
            (1, 1),
            None,
        );
        assert_eq!(actual.count, 3 * (w - 6));
        let mut reference = [[0.0; TERMS]; TERMS];
        for y in 3..6 {
            for x in 3..w - 3 {
                let mut terms = [0.0; TERMS];
                for (i, tap) in terms[..TAPS].iter_mut().enumerate() {
                    *tap = f64::from(plane.residual[(y - 3 + i / 7) * w + x - 3 + i % 7]);
                }
                let base = 2 * y * luma.width + 2 * x;
                terms[TAPS] = [0, 1, luma.width, luma.width + 1]
                    .into_iter()
                    .map(|i| f64::from(luma.residual[base + i]))
                    .sum::<f64>()
                    * 0.25;
                terms[TAPS + 1] = f64::from(plane.residual[y * w + x]);
                for (i, row) in reference.iter_mut().enumerate() {
                    for (sum, &v) in row.iter_mut().zip(&terms) {
                        *sum += terms[i] * v;
                    }
                }
            }
        }
        for (i, row) in reference.iter().enumerate() {
            for (j, &expected) in row.iter().enumerate() {
                assert_eq!(actual.at(i, j).to_bits(), expected.to_bits(), "{w} {i} {j}");
            }
        }
    }
}
