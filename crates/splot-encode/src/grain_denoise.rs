// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frequency-domain empirical Wiener pre-denoiser for film grain coding.
//!
//! Each plane is denoised independently in overlapping 16x16 blocks with an
//! orthonormal 2D separable DCT-II, per-band empirical Wiener shrinkage on the
//! 255 AC coefficients (preserving each transform block's DC coefficient before
//! overlap-add and rounding), and symmetric raised-cosine synthesis overlap-add
//! with per-sample weight normalization for exact unity gain across arbitrary
//! and odd plane dimensions.
//!
//! When a plane has at least [`MIN_PSD_BLOCKS`] non-overlapping 16x16 blocks,
//! a fast first pass over the quietest quarter of blocks estimates the 2D
//! colored noise power spectral shape so spatially correlated film grain is
//! attenuated uniformly across low and high frequencies rather than whitened,
//! while keeping clean frames near-unchanged and capping overall strength by
//! [`crate::Config::denoise_noise_level`].

use core::f64::consts::PI;
use core::num::NonZeroU8;

use crate::cancel::CancelToken;
use crate::error::Result;
use crate::frame::{PlaneStorage, SourceFrame, SourcePlanes};
use splot_recon::{PlaneSize, ReconSample};

/// Transform block side length in samples; 16x16 gives 255 AC subbands,
/// strong separation between coherent image edges and stationary grain, and
/// minimal DC leakage of spatially correlated noise.
const BLOCK_SIZE: usize = 16;

/// Number of samples per 2D transform block (`BLOCK_SIZE * BLOCK_SIZE`).
const BLOCK_AREA: usize = BLOCK_SIZE * BLOCK_SIZE;

/// Stride between overlapping blocks (50% overlap along each axis), giving
/// four phase-shifted estimates per interior sample and exact constant
/// overlap-add with the raised-cosine synthesis window.
const HOP_SIZE: usize = 8;

/// Target noise standard deviation on the 8-bit sample scale per unit of
/// [`crate::Config::denoise_noise_level`] (`1..=50`), placing level 20 at
/// `sigma = 6.0` (medium film grain) and level 50 at `sigma = 15.0` (heavy
/// film grain).
const SIGMA_PER_LEVEL: f64 = 0.30;

/// Empirical Wiener over-subtraction factor `alpha` in
/// `G(u,v) = max(0, |X(u,v)|^2 - alpha * P_n(u,v)) / (|X(u,v)|^2 + eps)`.
/// Under Gaussian noise a single DCT bin has `chi^2_1` power; `alpha = 2.0`
/// zeroes 84.3% of pure-noise bins (~79% variance removal per block, >90%
/// after 4-block overlap-add) while keeping `G > 0.87` on edges where
/// `|X|^2 >= 16 * P_n`.
const WIENER_ALPHA: f64 = 2.0;

/// Numerical stabilizer preventing division by zero in the Wiener gain.
const WIENER_EPS: f32 = 1e-6;

/// Minimum non-overlapping 16x16 blocks required to estimate the 2D colored
/// noise spectrum; smaller planes use a flat white-noise spectrum.
const MIN_PSD_BLOCKS: usize = 4;

/// Inverse fraction of non-overlapping blocks used as the quietest-block
/// anchor for the 2D noise spectral estimate (bottom 25%).
const FLAT_FRACTION_DIVISOR: usize = 4;

/// Variance headroom above the quietest-block anchor variance (`2x` in
/// standard deviation) so intensity-dependent grain in brighter or darker
/// regions is still attenuated while clean frames (`flat_var ~ 0`) stay
/// untouched.
const FLAT_VAR_HEADROOM: f64 = 4.0;

/// Lower and upper bounds on the normalized per-band spectral shape
/// `P(u,v) / mean(P)` before renormalization, preventing degenerate bins or
/// isolated texture harmonics from distorting the Wiener threshold.
const MIN_BAND_SHAPE: f64 = 0.25;
/// See [`MIN_BAND_SHAPE`].
const MAX_BAND_SHAPE: f64 = 8.0;

/// Precomputed orthonormal 16-point DCT-II basis, its transpose, and the
/// symmetric raised-cosine synthesis window.
struct Dct16Tables {
    fwd: [[f32; BLOCK_SIZE]; BLOCK_SIZE],
    inv: [[f32; BLOCK_SIZE]; BLOCK_SIZE],
    window: [f32; BLOCK_SIZE],
}

impl Dct16Tables {
    fn cached() -> &'static Self {
        static TABLES: std::sync::OnceLock<Dct16Tables> = std::sync::OnceLock::new();
        TABLES.get_or_init(Self::new)
    }

    #[cold]
    #[inline(never)]
    fn new() -> Self {
        let mut fwd = [[0.0f32; BLOCK_SIZE]; BLOCK_SIZE];
        let mut inv = [[0.0f32; BLOCK_SIZE]; BLOCK_SIZE];
        let mut window = [0.0f32; BLOCK_SIZE];
        let n_f = BLOCK_SIZE as f64;
        for (k, row) in fwd.iter_mut().enumerate() {
            let scale = if k == 0 {
                (1.0 / n_f).sqrt()
            } else {
                (2.0 / n_f).sqrt()
            };
            for (n, entry) in row.iter_mut().enumerate() {
                let c = (scale * (PI * (2 * n + 1) as f64 * k as f64 / (2.0 * n_f)).cos()) as f32;
                *entry = c;
                inv[n][k] = c;
            }
        }
        for (n, w) in window.iter_mut().enumerate() {
            let s = (PI * (n as f64 + 0.5) / n_f).sin();
            *w = (s * s) as f32;
        }
        Self { fwd, inv, window }
    }
}

/// Denoises every active plane of `frame` using a 2D DCT empirical Wiener
/// filter scaled to `level` (`1..=50`) and the frame's bit depth, checking
/// `cancel` between planes and block rows.
#[cold]
#[inline(never)]
pub(crate) fn denoise_frame(
    frame: &SourceFrame,
    level: NonZeroU8,
    cancel: &CancelToken,
) -> Result<SourceFrame> {
    let bit_depth = frame.bit_depth();
    let unit = f64::from(1u32 << (bit_depth.bits() - 8));
    let sigma = SIGMA_PER_LEVEL * f64::from(level.get()) * unit;
    let target_var = sigma * sigma;
    let max_sample = f32::from(bit_depth.max_sample());
    let sizes = frame.plane_sizes();
    let limits = (target_var, max_sample);
    let planes = match frame.planes() {
        SourcePlanes::Eight(planes) => {
            let sample = |value| value as u8;
            PlaneStorage::Eight(denoise_planes(planes, sizes, limits, sample, cancel)?)
        }
        SourcePlanes::Ten(planes) => {
            let sample = |value| value as u16;
            PlaneStorage::Ten(denoise_planes(planes, sizes, limits, sample, cancel)?)
        }
    };
    Ok(frame.with_planes(sizes, planes))
}

/// [`denoise_plane`] of each of the `planes` of the `sizes`.
fn denoise_planes<T: ReconSample>(
    planes: [(&[T], usize); 3],
    sizes: &[PlaneSize],
    limits: (f64, f32),
    sample: impl Fn(f32) -> T + Copy,
    cancel: &CancelToken,
) -> Result<[Vec<T>; 3]> {
    let mut denoised: [Vec<T>; 3] = Default::default();
    for ((out, (samples, _)), &size) in denoised.iter_mut().zip(planes).zip(sizes) {
        cancel.check()?;
        *out = denoise_plane(samples, size, limits, sample, cancel)?;
    }
    Ok(denoised)
}

/// Denoises one tightly packed plane of `size` with the noise variance and
/// the largest sample of `limits`; `sample` converts a rounded value in range.
#[cold]
#[inline(never)]
fn denoise_plane<T: ReconSample>(
    samples: &[T],
    size: PlaneSize,
    (target_var, max_sample): (f64, f32),
    sample: impl Fn(f32) -> T,
    cancel: &CancelToken,
) -> Result<Vec<T>> {
    let tables = Dct16Tables::cached();
    let (width, height) = (size.width(), size.height());
    let total = width * height;
    if total == 0 || samples.len() < total {
        return Ok(Vec::new());
    }
    let noise_psd = estimate_noise_psd(samples, width, height, target_var, tables, cancel)?;
    let mut accum = vec![0.0f32; total];
    let mut weights = vec![0.0f32; total];
    let row_origins = block_origins(height);
    let col_origins = block_origins(width);
    let mut block = [0.0f32; BLOCK_AREA];
    let mut freq = [0.0f32; BLOCK_AREA];
    let mut scratch = [0.0f32; BLOCK_AREA];

    for &top in &row_origins {
        cancel.check()?;
        for &left in &col_origins {
            load_block(samples, width, height, top, left, &mut block);
            transform_2d(&block, &mut freq, &mut scratch, &tables.fwd);
            for (coeff, &threshold) in freq.iter_mut().zip(&noise_psd).skip(1) {
                let power = *coeff * *coeff;
                let gain = (power - threshold).max(0.0) / (power + WIENER_EPS);
                *coeff *= gain;
            }
            transform_2d(&freq, &mut block, &mut scratch, &tables.inv);
            for r in 0..BLOCK_SIZE {
                let y = top + r;
                if y >= height {
                    break;
                }
                let wy = tables.window[r];
                let row_offset = y * width;
                for c in 0..BLOCK_SIZE {
                    let x = left + c;
                    if x >= width {
                        break;
                    }
                    let w = wy * tables.window[c];
                    let dst = row_offset + x;
                    accum[dst] += block[r * BLOCK_SIZE + c] * w;
                    weights[dst] += w;
                }
            }
        }
    }

    Ok(accum
        .iter()
        .zip(&weights)
        .map(|(&sum, &w)| {
            if w > 0.0 {
                sample((sum / w).round().clamp(0.0, max_sample))
            } else {
                T::default()
            }
        })
        .collect())
}

/// Estimates per-band Wiener shrinkage thresholds `alpha * P_n(u,v)` from the
/// quietest quarter of non-zero-energy non-overlapping 16x16 blocks, capped by
/// `target_var`. Exact-zero blocks (such as letterbox bars) are excluded from
/// the anchor while a completely flat plane returns zero thresholds.
#[cold]
#[inline(never)]
fn estimate_noise_psd<T: ReconSample>(
    samples: &[T],
    width: usize,
    height: usize,
    target_var: f64,
    tables: &Dct16Tables,
    cancel: &CancelToken,
) -> Result<[f32; BLOCK_AREA]> {
    let flat_threshold = (WIENER_ALPHA * target_var) as f32;
    let cols = width / BLOCK_SIZE;
    let rows = height / BLOCK_SIZE;
    let num_blocks = cols * rows;
    if num_blocks < MIN_PSD_BLOCKS {
        return Ok([flat_threshold; BLOCK_AREA]);
    }
    let mut energies = Vec::with_capacity(num_blocks);
    let mut block = [0.0f32; BLOCK_AREA];
    let mut freq = [0.0f32; BLOCK_AREA];
    let mut scratch = [0.0f32; BLOCK_AREA];
    for by in 0..rows {
        cancel.check()?;
        let top = by * BLOCK_SIZE;
        for bx in 0..cols {
            let left = bx * BLOCK_SIZE;
            if load_block(samples, width, height, top, left, &mut block) {
                continue;
            }
            transform_2d(&block, &mut freq, &mut scratch, &tables.fwd);
            let ac_energy: f64 = freq
                .iter()
                .skip(1)
                .map(|&c| f64::from(c) * f64::from(c))
                .sum();
            if ac_energy > 0.0 {
                energies.push((ac_energy, top, left));
            }
        }
    }
    if energies.is_empty() {
        return Ok([0.0; BLOCK_AREA]);
    }
    energies.sort_by(|a, b| a.0.total_cmp(&b.0));
    let anchor_len = (energies.len() / FLAT_FRACTION_DIVISOR)
        .max(MIN_PSD_BLOCKS)
        .min(energies.len());
    let mut psd = [0.0f64; BLOCK_AREA];
    for &(_, top, left) in &energies[..anchor_len] {
        cancel.check()?;
        load_block(samples, width, height, top, left, &mut block);
        transform_2d(&block, &mut freq, &mut scratch, &tables.fwd);
        for (dst, &c) in psd.iter_mut().zip(&freq).skip(1) {
            *dst += f64::from(c) * f64::from(c);
        }
    }
    let inv_anchor = 1.0 / anchor_len as f64;
    let mut mean_ac = 0.0;
    for val in psd.iter_mut().skip(1) {
        *val *= inv_anchor;
        mean_ac += *val;
    }
    let ac_bins = (BLOCK_AREA - 1) as f64;
    mean_ac /= ac_bins;
    if mean_ac <= 1e-9 {
        return Ok([0.0; BLOCK_AREA]);
    }
    let effective_var = target_var.min(FLAT_VAR_HEADROOM * mean_ac);
    let mut shape_sum = 0.0;
    for val in psd.iter_mut().skip(1) {
        *val = (*val / mean_ac).clamp(MIN_BAND_SHAPE, MAX_BAND_SHAPE);
        shape_sum += *val;
    }
    let norm = ac_bins / shape_sum;
    let mut thresholds = [0.0f32; BLOCK_AREA];
    for (dst, &shape) in thresholds.iter_mut().zip(&psd).skip(1) {
        *dst = (WIENER_ALPHA * effective_var * shape * norm) as f32;
    }
    Ok(thresholds)
}

/// Copies a 16x16 block anchored at `(top, left)` with edge replication,
/// returning `true` when every sample in the block has the same value.
fn load_block<T: ReconSample>(
    samples: &[T],
    width: usize,
    height: usize,
    top: usize,
    left: usize,
    block: &mut [f32; BLOCK_AREA],
) -> bool {
    let first = samples[top.min(height - 1) * width + left.min(width - 1)].to_u16();
    let mut constant = true;
    for r in 0..BLOCK_SIZE {
        let y = (top + r).min(height - 1);
        let row_offset = y * width;
        for c in 0..BLOCK_SIZE {
            let x = (left + c).min(width - 1);
            let sample = samples[row_offset + x].to_u16();
            constant &= sample == first;
            block[r * BLOCK_SIZE + c] = f32::from(sample);
        }
    }
    constant
}

/// Block start coordinates along an axis of length `len`, stepping by
/// [`HOP_SIZE`] and ending at `len.saturating_sub(BLOCK_SIZE)`.
fn block_origins(len: usize) -> Vec<usize> {
    if len <= BLOCK_SIZE {
        return vec![0];
    }
    let last = len - BLOCK_SIZE;
    let mut origins = Vec::with_capacity(last / HOP_SIZE + 2);
    let mut pos = 0;
    while pos < last {
        origins.push(pos);
        pos += HOP_SIZE;
    }
    origins.push(last);
    origins
}

/// Applies the separable 16-point 1D transform `basis` across rows and then
/// columns.
fn transform_2d(
    input: &[f32; BLOCK_AREA],
    output: &mut [f32; BLOCK_AREA],
    scratch: &mut [f32; BLOCK_AREA],
    basis: &[[f32; BLOCK_SIZE]; BLOCK_SIZE],
) {
    for r in 0..BLOCK_SIZE {
        let row = &input[r * BLOCK_SIZE..(r + 1) * BLOCK_SIZE];
        let dst_base = r * BLOCK_SIZE;
        for (k, coeffs) in basis.iter().enumerate() {
            let mut sum = 0.0f32;
            for (&a, &b) in coeffs.iter().zip(row) {
                sum += a * b;
            }
            scratch[dst_base + k] = sum;
        }
    }
    for c in 0..BLOCK_SIZE {
        for (k, coeffs) in basis.iter().enumerate() {
            let mut sum = 0.0f32;
            for (r, &a) in coeffs.iter().enumerate() {
                sum += a * scratch[r * BLOCK_SIZE + c];
            }
            output[k * BLOCK_SIZE + c] = sum;
        }
    }
}

#[cfg(test)]
mod tests {
    use splot_recon::{BitDepth, PixelFormat};

    use super::*;
    use crate::config::Config;

    #[test]
    fn dct_roundtrip_and_parseval_hold() {
        let tables = Dct16Tables::cached();
        let mut input = [0.0f32; BLOCK_AREA];
        for (i, slot) in input.iter_mut().enumerate() {
            *slot = ((i * 37 + 11) % 251) as f32;
        }
        let mut freq = [0.0f32; BLOCK_AREA];
        let mut recon = [0.0f32; BLOCK_AREA];
        let mut scratch = [0.0f32; BLOCK_AREA];
        transform_2d(&input, &mut freq, &mut scratch, &tables.fwd);
        transform_2d(&freq, &mut recon, &mut scratch, &tables.inv);
        let in_energy: f32 = input.iter().map(|v| v * v).sum();
        let freq_energy: f32 = freq.iter().map(|v| v * v).sum();
        assert!(
            (in_energy - freq_energy).abs() / in_energy < 1e-4,
            "Parseval mismatch: {in_energy} vs {freq_energy}"
        );
        for (a, b) in input.iter().zip(&recon) {
            assert!((a - b).abs() < 1e-3, "DCT roundtrip mismatch: {a} vs {b}");
        }
    }

    #[test]
    fn synthesis_window_satisfies_constant_overlap_add() {
        let tables = Dct16Tables::cached();
        for i in 0..HOP_SIZE {
            let sum = tables.window[i] + tables.window[i + HOP_SIZE];
            assert!((sum - 1.0).abs() < 1e-5, "COLA mismatch at {i}: {sum}");
        }
    }

    #[test]
    fn flat_frames_stay_exact_across_formats_and_bit_depths() {
        for (chroma, bit_depth, dims) in [
            (PixelFormat::Monochrome, BitDepth::Eight, (64, 48)),
            (PixelFormat::Yuv420, BitDepth::Eight, (73, 51)),
            (PixelFormat::Yuv422, BitDepth::Ten, (66, 36)),
            (PixelFormat::Yuv444, BitDepth::Ten, (5, 3)),
        ] {
            let mut cfg = Config::new(dims.0, dims.1);
            cfg.chroma = chroma;
            cfg.bit_depth = bit_depth;
            let sizes = cfg.plane_sizes().unwrap();
            let shift = bit_depth.bits() - 8;
            let planes = core::array::from_fn(|p| {
                let Some(s) = sizes.get(p) else {
                    return Vec::new();
                };
                vec![(117u16 + p as u16 * 23) << shift; s.width() * s.height()]
            });
            let frame = SourceFrame::new(&cfg, 0, planes).unwrap();
            let cancel = CancelToken::default();
            let denoised = denoise_frame(&frame, NonZeroU8::new(30).unwrap(), &cancel).unwrap();
            assert_eq!(
                denoised.planes(),
                frame.planes(),
                "{chroma:?} {bit_depth:?} {dims:?}"
            );
        }
    }

    #[test]
    fn letterbox_zero_bars_do_not_disable_picture_denoising() {
        let cfg = Config::new(128, 96);
        let cancel = CancelToken::default();
        for bar_level in [0u16, 16u16] {
            let mut y = vec![bar_level; 128 * 96];
            let mut state = 0x51a7_3319u32;
            for row in 16..80 {
                for col in 0..128 {
                    state ^= state << 13;
                    state ^= state >> 17;
                    state ^= state << 5;
                    let noise = (state % 19) as i32 - 9;
                    y[row * 128 + col] = (128 + noise) as u16;
                }
            }
            let u = vec![128u16; 64 * 48];
            let v = vec![128u16; 64 * 48];
            let frame = SourceFrame::new(&cfg, 0, [y, u, v]).unwrap();
            let denoised = denoise_frame(&frame, NonZeroU8::new(20).unwrap(), &cancel).unwrap();
            let active_std = |plane: &[u16]| {
                let slice = &plane[16 * 128..80 * 128];
                let mean = slice.iter().map(|&s| f64::from(s)).sum::<f64>() / slice.len() as f64;
                (slice
                    .iter()
                    .map(|&s| (f64::from(s) - mean).powi(2))
                    .sum::<f64>()
                    / slice.len() as f64)
                    .sqrt()
            };
            let src_std = active_std(&frame.samples()[0]);
            let dst_std = active_std(&denoised.samples()[0]);
            assert!(
                dst_std < src_std * 0.45,
                "letterbox bar {bar_level} disabled denoising: active std {src_std:.2} -> {dst_std:.2}"
            );
        }
    }

    #[test]
    fn denoiser_respects_cancellation_token() {
        let cfg = Config::new(64, 64);
        let frame = SourceFrame::new(
            &cfg,
            0,
            [vec![128; 64 * 64], vec![128; 32 * 32], vec![128; 32 * 32]],
        )
        .unwrap();
        let cancel = CancelToken::default();
        cancel.cancel();
        assert!(matches!(
            denoise_frame(&frame, NonZeroU8::new(20).unwrap(), &cancel),
            Err(crate::Error::Cancelled)
        ));
    }

    #[test]
    fn denoiser_removes_white_and_correlated_noise_without_dc_drift_or_seams() {
        for (chroma, bit_depth, correlated) in [
            (PixelFormat::Monochrome, BitDepth::Eight, false),
            (PixelFormat::Yuv420, BitDepth::Eight, false),
            (PixelFormat::Yuv420, BitDepth::Eight, true),
            (PixelFormat::Yuv422, BitDepth::Ten, false),
            (PixelFormat::Yuv444, BitDepth::Ten, true),
        ] {
            let mut cfg = Config::new(128, 96);
            cfg.chroma = chroma;
            cfg.bit_depth = bit_depth;
            let sizes = cfg.plane_sizes().unwrap();
            let shift = bit_depth.bits() - 8;
            let scale = f64::from(1u32 << shift);
            let max = i32::from(bit_depth.max_sample());
            let mid = 128i32 << shift;
            let mut state = 0x1234_5679u32;
            let planes = core::array::from_fn(|p| {
                let Some(size) = sizes.get(p) else {
                    return Vec::new();
                };
                let (w, h) = (size.width(), size.height());
                let mut raw = vec![0.0f64; w * h];
                for sample in &mut raw {
                    state ^= state << 13;
                    state ^= state >> 17;
                    state ^= state << 5;
                    *sample = ((state % 19) as i32 - 9) as f64 * scale;
                }
                if correlated {
                    let mut filt = vec![0.0f64; w * h];
                    for i in 0..w * h {
                        let left = if i % w > 0 { filt[i - 1] } else { 0.0 };
                        let up = if i >= w { filt[i - w] } else { 0.0 };
                        filt[i] = raw[i] + 0.45 * left + 0.25 * up;
                    }
                    raw = filt.into_iter().map(|v| 0.7 * v).collect();
                }
                raw.into_iter()
                    .map(|n| (mid + n.round() as i32).clamp(0, max) as u16)
                    .collect()
            });
            let noisy = SourceFrame::new(&cfg, 0, planes).unwrap();
            let cancel = CancelToken::default();
            let denoised = denoise_frame(&noisy, NonZeroU8::new(25).unwrap(), &cancel).unwrap();
            for (p, size) in sizes.iter().enumerate() {
                let src = &noisy.samples()[p];
                let out = &denoised.samples()[p];
                let mean =
                    |s: &[u16]| s.iter().map(|&v| f64::from(v)).sum::<f64>() / s.len() as f64;
                let std = |s: &[u16], m: f64| {
                    (s.iter().map(|&v| (f64::from(v) - m).powi(2)).sum::<f64>() / s.len() as f64)
                        .sqrt()
                };
                let (ms, md) = (mean(src), mean(out));
                let (ss, sd) = (std(src, ms), std(out, md));
                assert!(
                    (ms - md).abs() < 0.25 * scale,
                    "{chroma:?} {bit_depth:?} corr={correlated} p{p}: DC drifted {ms} -> {md}"
                );
                assert!(
                    sd < ss * 0.45,
                    "{chroma:?} {bit_depth:?} corr={correlated} p{p}: noise barely reduced {ss:.2} -> {sd:.2}"
                );
                let (w, h) = (size.width(), size.height());
                let (mut hb_e, mut hb_n, mut hi_e, mut hi_n) = (0.0, 0usize, 0.0, 0usize);
                for y in 0..h {
                    for x in 1..w {
                        let d = f64::from(out[y * w + x]) - f64::from(out[y * w + x - 1]);
                        if x % HOP_SIZE == 0 {
                            hb_e += d * d;
                            hb_n += 1;
                        } else {
                            hi_e += d * d;
                            hi_n += 1;
                        }
                    }
                }
                let hb_rms = (hb_e / hb_n.max(1) as f64).sqrt();
                let hi_rms = (hi_e / hi_n.max(1) as f64).sqrt();
                assert!(
                    hb_rms <= hi_rms * 1.25 + 0.1 * scale,
                    "{chroma:?} {bit_depth:?} corr={correlated} p{p}: horizontal block seam {hb_rms:.3} vs {hi_rms:.3}"
                );
                let (mut vb_e, mut vb_n, mut vi_e, mut vi_n) = (0.0, 0usize, 0.0, 0usize);
                for y in 1..h {
                    for x in 0..w {
                        let d = f64::from(out[y * w + x]) - f64::from(out[(y - 1) * w + x]);
                        if y % HOP_SIZE == 0 {
                            vb_e += d * d;
                            vb_n += 1;
                        } else {
                            vi_e += d * d;
                            vi_n += 1;
                        }
                    }
                }
                let vb_rms = (vb_e / vb_n.max(1) as f64).sqrt();
                let vi_rms = (vi_e / vi_n.max(1) as f64).sqrt();
                assert!(
                    vb_rms <= vi_rms * 1.25 + 0.1 * scale,
                    "{chroma:?} {bit_depth:?} corr={correlated} p{p}: vertical block seam {vb_rms:.3} vs {vi_rms:.3}"
                );
            }
        }
    }
}
