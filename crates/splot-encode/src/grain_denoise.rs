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

use super::sort_by_score;
use core::f64::consts::PI;
use core::num::NonZeroU8;
use fearless_simd::{
    Select as _, Simd, SimdBase as _, SimdCombine as _, SimdCvtFloat as _, SimdCvtTruncate as _,
    SimdFloat as _, SimdInt as _, SimdMask as _, SimdNarrow as _, SimdSplit as _, SimdWiden as _,
    f32x16, i32x16, u16x16,
};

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
#[cfg(test)]
#[cold]
#[inline(never)]
pub(crate) fn denoise_frame(
    backend: Option<splot_core::simd::SimdBackend>,
    frame: &SourceFrame,
    level: NonZeroU8,
    cancel: &CancelToken,
) -> Result<SourceFrame> {
    denoise_with_history(backend, frame, None, level, cancel)
}

/// Denoises every active plane of `frame` using temporal Wiener residual
/// shrinkage against denoised `prev` (when compatible and not a scene cut)
/// followed by a 2D DCT empirical Wiener filter scaled to `level` (`1..=50`)
/// and bit depth.
#[cold]
#[inline(never)]
pub(crate) fn denoise_with_history(
    backend: Option<splot_core::simd::SimdBackend>,
    frame: &SourceFrame,
    prev: Option<&SourceFrame>,
    level: NonZeroU8,
    cancel: &CancelToken,
) -> Result<SourceFrame> {
    let bit_depth = frame.bit_depth();
    let unit = f64::from(1u32 << (bit_depth.bits() - 8));
    let sigma = SIGMA_PER_LEVEL * f64::from(level.get()) * unit;
    let sizes = frame.plane_sizes();
    let sub = if sizes.len() > 1 {
        (
            usize::from(sizes[1].width() < sizes[0].width()),
            usize::from(sizes[1].height() < sizes[0].height()),
        )
    } else {
        (0, 0)
    };
    let prev = prev.filter(|prev| prev.bit_depth() == bit_depth && prev.plane_sizes() == sizes);
    let limits = (sigma * sigma, f32::from(bit_depth.max_sample()), unit);
    let planes = match frame.planes() {
        SourcePlanes::Eight(planes) => PlaneStorage::Eight(denoise_planes(
            backend,
            planes,
            prev.and_then(SourceFrame::planes_of::<u8>),
            sizes,
            sub,
            limits,
            cancel,
        )?),
        SourcePlanes::Ten(planes) => PlaneStorage::Ten(denoise_planes(
            backend,
            planes,
            prev.and_then(SourceFrame::planes_of::<u16>),
            sizes,
            sub,
            limits,
            cancel,
        )?),
    };
    Ok(frame.with_planes(sizes, planes))
}

/// [`denoise_plane`] of each of the `planes` of the `sizes`.
#[cold]
fn denoise_planes<T: ReconSample>(
    backend: Option<splot_core::simd::SimdBackend>,
    planes: [(&[T], usize); 3],
    prev: Option<[(&[T], usize); 3]>,
    sizes: &[PlaneSize],
    sub: (usize, usize),
    (target_var, max_sample, unit): (f64, f32, f64),
    cancel: &CancelToken,
) -> Result<[Vec<T>; 3]> {
    let tables = Dct16Tables::cached();
    let mut luma_mvs: Option<(Vec<(isize, isize)>, usize)> = None;
    let prev = prev.filter(|prev| {
        let Some(&luma_size) = sizes.first() else {
            return false;
        };
        !scene_cut_sad(planes[0].0, prev[0].0, luma_size, unit)
    });
    let mut denoised: [Vec<T>; 3] = Default::default();
    let mut temp = Vec::new();
    for (idx, ((out, (samples, _)), &size)) in
        denoised.iter_mut().zip(planes).zip(sizes).enumerate()
    {
        cancel.check()?;
        let (w, h) = (size.width(), size.height());
        let mut cached_psd_buf = [0.0f32; BLOCK_AREA];
        let (src, has_cached_psd) = if let Some(prev_planes) = prev
            && w >= BLOCK_SIZE
            && h >= BLOCK_SIZE
            && samples.len() >= w * h
            && prev_planes[idx].0.len() >= w * h
        {
            let (psd, est_var) =
                estimate_noise_psd_simd(backend, samples, (w, h), target_var, tables, cancel)?;
            if est_var >= 0.64 * unit * unit {
                if idx == 0 {
                    let cols = w.div_ceil(BLOCK_SIZE);
                    let mvs = estimate_block_mvs(samples, prev_planes[0].0, w, h);
                    temporal_shrink(
                        samples,
                        prev_planes[0].0,
                        (w, h),
                        (BLOCK_SIZE, BLOCK_SIZE),
                        &mvs,
                        cols,
                        (0, 0),
                        (est_var, max_sample),
                        &mut temp,
                    );
                    luma_mvs = Some((mvs, cols));
                } else if let Some((ref mvs, mv_cols)) = luma_mvs {
                    temporal_shrink(
                        samples,
                        prev_planes[idx].0,
                        (w, h),
                        ((BLOCK_SIZE >> sub.0).max(1), (BLOCK_SIZE >> sub.1).max(1)),
                        mvs,
                        mv_cols,
                        sub,
                        (est_var, max_sample),
                        &mut temp,
                    );
                } else {
                    temp.clear();
                }
                if temp.is_empty() {
                    cached_psd_buf = psd;
                    (samples, true)
                } else {
                    (temp.as_slice(), false)
                }
            } else {
                cached_psd_buf = psd;
                (samples, true)
            }
        } else {
            (samples, false)
        };
        let cached_psd = has_cached_psd.then_some(&cached_psd_buf);
        *out = denoise_plane_simd(
            backend,
            src,
            size,
            (target_var, max_sample),
            cached_psd,
            cancel,
        )?;
    }
    Ok(denoised)
}

#[cold]
fn estimate_noise_psd_simd<T: ReconSample>(
    backend: Option<splot_core::simd::SimdBackend>,
    samples: &[T],
    (width, height): (usize, usize),
    target_var: f64,
    tables: &Dct16Tables,
    cancel: &CancelToken,
) -> Result<([f32; BLOCK_AREA], f64)> {
    #[cfg(target_arch = "x86_64")]
    if let Some(simd) = backend.and_then(splot_core::simd::SimdBackend::avx512_token) {
        return estimate_noise_psd(simd, samples, width, height, target_var, tables, cancel);
    }
    crate::kernels::encode_simd!(backend, simd => {
        estimate_noise_psd(simd, samples, width, height, target_var, tables, cancel)
    })
}

#[cold]
fn denoise_plane_simd<T: ReconSample>(
    backend: Option<splot_core::simd::SimdBackend>,
    samples: &[T],
    size: PlaneSize,
    limits: (f64, f32),
    cached_psd: Option<&[f32; BLOCK_AREA]>,
    cancel: &CancelToken,
) -> Result<Vec<T>> {
    #[cfg(target_arch = "x86_64")]
    if let Some(simd) = backend.and_then(splot_core::simd::SimdBackend::avx512_token) {
        return denoise_plane(simd, samples, size, limits, cached_psd, cancel);
    }
    crate::kernels::encode_simd!(backend, simd => {
        denoise_plane(simd, samples, size, limits, cached_psd, cancel)
    })
}

/// Returns `true` when strided luma mean absolute difference exceeds `20 * unit`.
#[cold]
fn scene_cut_sad<T: ReconSample>(cur: &[T], prev: &[T], size: PlaneSize, unit: f64) -> bool {
    let (w, h) = (size.width(), size.height());
    if cur.len() < w * h || prev.len() < w * h {
        return true;
    }
    let mut sad = 0u64;
    let mut count = 0u64;
    for y in (0..h).step_by(4) {
        let row = y * w;
        for x in (0..w).step_by(4) {
            sad += u64::from(cur[row + x].to_u16().abs_diff(prev[row + x].to_u16()));
            count += 1;
        }
    }
    count > 0 && (sad as f64 / count as f64) > 20.0 * unit
}

/// Hierarchical coarse-to-fine integer block-matching MVs `(dx, dy)` in
/// `[-7..=7] x [-7..=7]` per 16x16 luma block.
#[cold]
fn estimate_block_mvs<T: ReconSample>(
    cur: &[T],
    prev: &[T],
    w: usize,
    h: usize,
) -> Vec<(isize, isize)> {
    let cols = w.div_ceil(BLOCK_SIZE);
    let rows = h.div_ceil(BLOCK_SIZE);
    let mut mvs = Vec::with_capacity(rows * cols);
    for by in 0..rows {
        let y0 = by * BLOCK_SIZE;
        let y1 = (y0 + BLOCK_SIZE).min(h);
        for bx in 0..cols {
            let x0 = bx * BLOCK_SIZE;
            let x1 = (x0 + BLOCK_SIZE).min(w);
            let eval = |dx: isize, dy: isize| {
                let mut sad = 0u64;
                for y in (y0..y1).step_by(2) {
                    let py = (y as isize + dy).clamp(0, h as isize - 1) as usize;
                    let cr = &cur[y * w..];
                    let pr = &prev[py * w..];
                    for x in (x0..x1).step_by(2) {
                        let px = (x as isize + dx).clamp(0, w as isize - 1) as usize;
                        sad += u64::from(cr[x].to_u16().abs_diff(pr[px].to_u16()));
                    }
                }
                sad
            };
            let mut best = (eval(0, 0), 0isize, 0isize);
            for step in [4isize, 2, 1] {
                let (cx, cy) = (best.1, best.2);
                for dy in [cy - step, cy, cy + step] {
                    if !(-7..=7).contains(&dy) {
                        continue;
                    }
                    for dx in [cx - step, cx, cx + step] {
                        if (dx == cx && dy == cy) || !(-7..=7).contains(&dx) {
                            continue;
                        }
                        let sad = eval(dx, dy);
                        if (sad, dy.abs() + dx.abs()) < (best.0, best.1.abs() + best.2.abs()) {
                            best = (sad, dx, dy);
                        }
                    }
                }
            }
            mvs.push((best.1, best.2));
        }
    }
    mvs
}

/// Applies block-matched temporal Wiener shrinkage toward denoised `prev`.
#[expect(
    clippy::too_many_arguments,
    reason = "plane dimensions, MVs, subsampling and Wiener bounds are explicit"
)]
#[cold]
fn temporal_shrink<T: ReconSample>(
    cur: &[T],
    prev: &[T],
    (width, height): (usize, usize),
    (bw, bh): (usize, usize),
    mvs: &[(isize, isize)],
    mv_cols: usize,
    (sx, sy): (usize, usize),
    (sigma2, max_sample): (f64, f32),
    out: &mut Vec<T>,
) {
    out.clear();
    out.extend_from_slice(&cur[..width * height]);
    let cols = width.div_ceil(bw);
    let rows = height.div_ceil(bh);
    for by in 0..rows {
        let y0 = by * bh;
        let y1 = (y0 + bh).min(height);
        for bx in 0..cols {
            let x0 = bx * bw;
            let x1 = (x0 + bw).min(width);
            let mv_idx = by * mv_cols + bx;
            let (ldx, ldy) = mvs.get(mv_idx).copied().unwrap_or((0, 0));
            let dx = ldx / (1isize << sx);
            let dy = ldy / (1isize << sy);
            let mut sse = 0.0f64;
            let area = ((y1 - y0) * (x1 - x0)) as f64;
            for y in y0..y1 {
                let py = (y as isize + dy).clamp(0, height as isize - 1) as usize;
                for x in x0..x1 {
                    let px = (x as isize + dx).clamp(0, width as isize - 1) as usize;
                    let delta = f64::from(cur[y * width + x].to_u16())
                        - f64::from(prev[py * width + px].to_u16());
                    sse += delta * delta;
                }
            }
            let rel = (1.0 - sse / (6.0 * sigma2 * area)).clamp(0.0, 1.0);
            if rel <= 0.0 {
                continue;
            }
            let max_alpha = 0.45 * rel;
            for y in y0..y1 {
                let py = (y as isize + dy).clamp(0, height as isize - 1) as usize;
                for x in x0..x1 {
                    let px = (x as isize + dx).clamp(0, width as isize - 1) as usize;
                    let cur_val = f64::from(cur[y * width + x].to_u16());
                    let prev_val = f64::from(prev[py * width + px].to_u16());
                    let diff = cur_val - prev_val;
                    let alpha = (sigma2 / (sigma2 + 2.0 * diff * diff)).min(max_alpha);
                    let blended = (cur_val - alpha * diff)
                        .round()
                        .clamp(0.0, f64::from(max_sample)) as u16;
                    if let Ok(sample) = T::try_from_u16(blended) {
                        out[y * width + x] = sample;
                    }
                }
            }
        }
    }
}

/// Scales the per-band Wiener over-subtraction threshold for one DCT block:
/// flat noisy blocks keep full strength (`1.0`) while blocks with strong
/// directional edges or coherent low-frequency structure taper down toward
/// near-MMSE shrinkage (`0.45`) to preserve real detail.
fn block_wiener_scale(freq: &[f32; BLOCK_AREA], noise_energy: f32) -> f32 {
    if noise_energy <= WIENER_EPS {
        return 1.0;
    }
    let ac_e: f32 = freq[1..].iter().map(|&c| c * c).sum();
    let snr = (ac_e / noise_energy - 1.0).max(0.0);
    if snr <= 1.5 {
        return 1.0;
    }
    let row0_e: f32 = freq[1..BLOCK_SIZE].iter().map(|&c| c * c).sum();
    let col0_e: f32 = (1..BLOCK_SIZE)
        .map(|r| {
            let c = freq[r * BLOCK_SIZE];
            c * c
        })
        .sum();
    let mut low_e = 0.0f32;
    for r in 0..4 {
        let start = usize::from(r == 0);
        for c in start..4 {
            let v = freq[r * BLOCK_SIZE + c];
            low_e += v * v;
        }
    }
    let energy_w = ((snr - 1.5) / 6.0).clamp(0.0, 1.0);
    let dir_w = (((row0_e + col0_e) / (ac_e + WIENER_EPS) - 0.35) / 0.30).clamp(0.0, 1.0);
    let low_w = ((low_e / (ac_e + WIENER_EPS) - 0.50) / 0.30).clamp(0.0, 1.0);
    let protect = (energy_w * (0.45 + 0.55 * dir_w.max(low_w))).clamp(0.0, 1.0);
    1.0 - 0.55 * protect
}

/// Denoises one tightly packed plane of `size` with the noise variance and
/// the largest sample of `limits`.
///
/// Each block fits horizontally unless the plane is narrower than one block.
/// In that case zero window weights keep the extra lanes from contributing
/// to the next row. Both accumulators include space for the final store.
#[cold]
#[inline(never)]
fn denoise_plane<S: Simd, T: ReconSample>(
    simd: S,
    samples: &[T],
    size: PlaneSize,
    (target_var, max_sample): (f64, f32),
    cached_psd: Option<&[f32; BLOCK_AREA]>,
    cancel: &CancelToken,
) -> Result<Vec<T>> {
    let tables = Dct16Tables::cached();
    let (width, height) = (size.width(), size.height());
    let total = width * height;
    if total == 0 || samples.len() < total {
        return Ok(Vec::new());
    }
    let noise_psd = match cached_psd {
        Some(&psd) => psd,
        None => estimate_noise_psd(simd, samples, width, height, target_var, tables, cancel)?.0,
    };
    let noise_energy = noise_psd[1..].iter().sum::<f32>() / WIENER_ALPHA as f32;
    simd.vectorize(
        #[inline(always)]
        || {
            let mut accum = vec![0.0f32; total + BLOCK_SIZE - 1];
            let mut weights = vec![0.0f32; total + BLOCK_SIZE - 1];
            let mut block = [0.0f32; BLOCK_AREA];
            let mut freq = [0.0f32; BLOCK_AREA];

            let mut window = tables.window;
            window[width.min(BLOCK_SIZE)..].fill(0.0);
            let horizontal = f32x16::load_array(simd, window);
            for top in block_origins(height) {
                cancel.check()?;
                for left in block_origins(width) {
                    load_block(simd, samples, (width, height), (top, left), &mut block);
                    transform_2d(simd, &block, &mut freq, &tables.fwd, &tables.inv);
                    let dc = freq[0];
                    let alpha_scale = f32x16::splat(simd, block_wiener_scale(&freq, noise_energy));
                    for (row, thresholds) in freq
                        .as_chunks_mut::<BLOCK_SIZE>()
                        .0
                        .iter_mut()
                        .zip(noise_psd.as_chunks().0)
                    {
                        let coeff = f32x16::load_array_ref(simd, row);
                        let floor = f32x16::load_array_ref(simd, thresholds) * alpha_scale;
                        let power = coeff * coeff;
                        let gain = (power - floor).max(0.0) / (power + WIENER_EPS);
                        (coeff * gain).store_array(row);
                    }
                    freq[0] = dc;
                    transform_2d(simd, &freq, &mut block, &tables.inv, &tables.fwd);
                    for (r, row) in block
                        .as_chunks::<BLOCK_SIZE>()
                        .0
                        .iter()
                        .take(height - top)
                        .enumerate()
                    {
                        let weight = horizontal * tables.window[r];
                        let start = (top + r) * width + left;
                        let sums = &mut accum[start..][..BLOCK_SIZE];
                        let total_weight = &mut weights[start..][..BLOCK_SIZE];
                        let value = f32x16::load_array_ref(simd, row);
                        (f32x16::from_slice(simd, sums) + value * weight).store_slice(sums);
                        (f32x16::from_slice(simd, total_weight) + weight).store_slice(total_weight);
                    }
                }
            }
            let mut output = vec![T::default(); total];
            for ((sum, w), dst) in accum
                .as_chunks::<BLOCK_SIZE>()
                .0
                .iter()
                .zip(weights.as_chunks().0)
                .zip(output.chunks_mut(BLOCK_SIZE))
            {
                let w = f32x16::load_array_ref(simd, w);
                let sum = f32x16::load_array_ref(simd, sum);
                let v = w.simd_gt(0.0).select(sum / w, f32x16::splat(simd, 0.0));
                let (lo, hi) = i32x16::truncate_from(v.max(0.0).min(max_sample).round()).split();
                let words = lo.narrow(hi).cast_unsigned();
                let len = dst.len();
                if let Some(out) = T::u16_slice_mut(dst) {
                    out.copy_from_slice(&<[u16; BLOCK_SIZE]>::from(words)[..len]);
                } else if let Some(out) = T::u8_slice_mut(dst) {
                    let (lo, hi) = words.split();
                    out.copy_from_slice(&<[u8; BLOCK_SIZE]>::from(lo.narrow(hi))[..len]);
                }
            }
            Ok(output)
        },
    )
}

/// Estimates per-band Wiener shrinkage thresholds `alpha * P_n(u,v)` from the
/// quietest quarter of non-zero-energy non-overlapping 16x16 blocks, capped by
/// `target_var`. Exact-zero blocks (such as letterbox bars) are excluded from
/// the anchor while a completely flat plane returns zero thresholds.
#[cold]
#[inline(never)]
fn estimate_noise_psd<S: Simd, T: ReconSample>(
    simd: S,
    samples: &[T],
    width: usize,
    height: usize,
    target_var: f64,
    tables: &Dct16Tables,
    cancel: &CancelToken,
) -> Result<([f32; BLOCK_AREA], f64)> {
    let flat_threshold = (WIENER_ALPHA * target_var) as f32;
    let cols = width / BLOCK_SIZE;
    let rows = height / BLOCK_SIZE;
    let num_blocks = cols * rows;
    if num_blocks < MIN_PSD_BLOCKS {
        return Ok(([flat_threshold; BLOCK_AREA], target_var));
    }
    let mut energies = Vec::with_capacity(num_blocks);
    let mut iso_energies = Vec::with_capacity(num_blocks);
    let mut block = [0.0f32; BLOCK_AREA];
    let mut freq = [0.0f32; BLOCK_AREA];
    for by in 0..rows {
        cancel.check()?;
        let top = by * BLOCK_SIZE;
        for bx in 0..cols {
            let left = bx * BLOCK_SIZE;
            if load_block(simd, samples, (width, height), (top, left), &mut block) {
                continue;
            }
            transform_2d(simd, &block, &mut freq, &tables.fwd, &tables.inv);
            let ac_energy: f64 = freq
                .iter()
                .skip(1)
                .map(|&c| f64::from(c) * f64::from(c))
                .sum();
            if ac_energy > 0.0 {
                let row0_e: f64 = freq[1..BLOCK_SIZE]
                    .iter()
                    .map(|&c| f64::from(c) * f64::from(c))
                    .sum();
                let col0_e: f64 = (1..BLOCK_SIZE)
                    .map(|r| {
                        let c = f64::from(freq[r * BLOCK_SIZE]);
                        c * c
                    })
                    .sum();
                let (hi, lo) = (row0_e.max(col0_e), row0_e.min(col0_e));
                let entry = (ac_energy, top * width + left);
                if row0_e + col0_e <= 0.55 * ac_energy && hi <= 6.0 * lo + 0.15 * ac_energy {
                    iso_energies.push(entry);
                }
                energies.push(entry);
            }
        }
    }
    if iso_energies.len() >= MIN_PSD_BLOCKS {
        energies = iso_energies;
    }
    if energies.is_empty() {
        return Ok(([0.0; BLOCK_AREA], 0.0));
    }
    sort_by_score(&mut energies);
    let anchor_len = (energies.len() / FLAT_FRACTION_DIVISOR)
        .max(MIN_PSD_BLOCKS)
        .min(energies.len());
    let anchor_med = energies[anchor_len / 2].0;
    let trimmed_len = energies[..anchor_len]
        .partition_point(|&(e, _)| e <= 2.5 * anchor_med)
        .max(MIN_PSD_BLOCKS.min(anchor_len));
    let mut psd = [0.0f64; BLOCK_AREA];
    for &(_, start) in &energies[..trimmed_len] {
        cancel.check()?;
        let (top, left) = (start / width, start % width);
        load_block(simd, samples, (width, height), (top, left), &mut block);
        transform_2d(simd, &block, &mut freq, &tables.fwd, &tables.inv);
        for (dst, &c) in psd.iter_mut().zip(&freq).skip(1) {
            *dst += f64::from(c) * f64::from(c);
        }
    }
    let inv_anchor = 1.0 / trimmed_len as f64;
    let mut mean_ac = 0.0;
    for val in psd.iter_mut().skip(1) {
        *val *= inv_anchor;
        mean_ac += *val;
    }
    let ac_bins = (BLOCK_AREA - 1) as f64;
    mean_ac /= ac_bins;
    if mean_ac <= 1e-9 {
        return Ok(([0.0; BLOCK_AREA], 0.0));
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
    Ok((thresholds, effective_var))
}

/// Copies a 16x16 block anchored at `(top, left)` with edge replication,
/// returning `true` when every sample in the block has the same value.
fn load_block<S: Simd, T: ReconSample>(
    simd: S,
    samples: &[T],
    (width, height): (usize, usize),
    (top, left): (usize, usize),
    block: &mut [f32; BLOCK_AREA],
) -> bool {
    simd.vectorize(
        #[inline(always)]
        || {
            let first = u16x16::splat(simd, samples[top * width + left].to_u16());
            let mut different = u16x16::splat(simd, 0);
            let len = (width - left).min(BLOCK_SIZE);
            for (r, dst) in block.as_chunks_mut::<BLOCK_SIZE>().0.iter_mut().enumerate() {
                let start = (top + r).min(height - 1) * width + left;
                let row = &samples[start..][..len];
                let values = if let Some(row) = row.first_chunk() {
                    T::lanes(simd, row)
                } else {
                    let mut padded = [row[len - 1]; BLOCK_SIZE];
                    padded[..len].copy_from_slice(row);
                    T::lanes(simd, &padded)
                };
                different |= values ^ first;
                let (lo, hi) = values.widen();
                f32x16::float_from(lo.combine(hi).cast_signed()).store_array(dst);
            }
            different.simd_eq(0).all_true()
        },
    )
}

/// Block start coordinates along an axis of length `len`, stepping by
/// [`HOP_SIZE`] and ending at `len.saturating_sub(BLOCK_SIZE)`.
fn block_origins(len: usize) -> impl Iterator<Item = usize> {
    let last = len.saturating_sub(BLOCK_SIZE);
    (0..last).step_by(HOP_SIZE).chain([last])
}

/// Use the transposed basis across each row and the original basis
/// down each column. Each lane keeps the scalar order of products.
fn transform_2d<S: Simd>(
    simd: S,
    input: &[f32; BLOCK_AREA],
    output: &mut [f32; BLOCK_AREA],
    basis: &[[f32; BLOCK_SIZE]; BLOCK_SIZE],
    transposed: &[[f32; BLOCK_SIZE]; BLOCK_SIZE],
) {
    simd.vectorize(
        #[inline(always)]
        || {
            let columns = transposed.map(|row| f32x16::load_array(simd, row));
            let mut scratch = [f32x16::splat(simd, 0.0); BLOCK_SIZE];
            for (row, dst) in input.chunks_exact(BLOCK_SIZE).zip(&mut scratch) {
                *dst = product(row, &columns);
            }
            for (row, dst) in basis.iter().zip(output.chunks_exact_mut(BLOCK_SIZE)) {
                product(row, &scratch).store_slice(dst);
            }
        },
    );
}

#[expect(
    clippy::inline_always,
    reason = "use the target features of the transform"
)]
#[inline(always)]
fn product<S: Simd>(weights: &[f32], rows: &[f32x16<S>; BLOCK_SIZE]) -> f32x16<S> {
    let mut sum = f32x16::splat(rows[0].simd, 0.0);
    for (&weight, &row) in weights.iter().zip(rows) {
        sum += row * weight;
    }
    sum
}

#[cfg(test)]
pub(super) fn denoised_frame(frame: &SourceFrame, level: u8) -> SourceFrame {
    let level = NonZeroU8::new(level).unwrap();
    denoise_frame(crate::simd_backend(), frame, level, &CancelToken::default()).unwrap()
}

#[cfg(test)]
mod tests {
    use splot_recon::{BitDepth, PixelFormat};

    use super::*;
    use crate::config::Config;

    #[test]
    fn both_transforms_match_ordered_scalar_sums() {
        let t = Dct16Tables::cached();
        let mut rng = crate::test_support::Rng::new(0xdac7);
        let mut actual = [0.0; BLOCK_AREA];
        for input in [
            [0.0; BLOCK_AREA],
            [1023.0; BLOCK_AREA],
            core::array::from_fn(|i| if i % 2 == 0 { 1023.0 } else { 0.0 }),
            core::array::from_fn(|_| rng.below(2047) as f32 - 1023.0),
        ] {
            for (basis, transpose) in [(&t.fwd, &t.inv), (&t.inv, &t.fwd)] {
                crate::kernels::encode_simd!(simd => transform_2d(simd, &input, &mut actual, basis, transpose));
                for (i, v) in actual.iter().enumerate() {
                    let (u, k) = (i / BLOCK_SIZE, i % BLOCK_SIZE);
                    let mut sum = 0.0f32;
                    for (r, src) in input.chunks_exact(BLOCK_SIZE).enumerate() {
                        let row = src.iter().zip(basis[k]).fold(0.0, |s, (&x, b)| s + b * x);
                        sum += basis[u][r] * row;
                    }
                    assert_eq!(v.to_bits(), sum.to_bits(), "coefficient {i}");
                }
            }
        }
    }

    #[test]
    fn dct_roundtrip_and_parseval_hold() {
        let tables = Dct16Tables::cached();
        let input = core::array::from_fn(|i| ((i * 37 + 11) % 251) as f32);
        let mut freq = [0.0f32; BLOCK_AREA];
        let mut recon = [0.0f32; BLOCK_AREA];
        crate::kernels::encode_simd!(simd => transform_2d(simd, &input, &mut freq, &tables.fwd, &tables.inv));
        crate::kernels::encode_simd!(simd => transform_2d(simd, &freq, &mut recon, &tables.inv, &tables.fwd));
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
            let denoised = denoised_frame(&frame, 30);
            assert_eq!(
                denoised.planes(),
                frame.planes(),
                "{chroma:?} {bit_depth:?} {dims:?}"
            );
        }
    }

    fn mean_std(s: &[u16]) -> (f64, f64) {
        let mean = s.iter().map(|&v| f64::from(v)).sum::<f64>() / s.len() as f64;
        let var = s
            .iter()
            .map(|&v| (f64::from(v) - mean).powi(2))
            .sum::<f64>()
            / s.len() as f64;
        (mean, var.sqrt())
    }

    #[test]
    fn letterbox_zero_bars_do_not_disable_picture_denoising() {
        let cfg = Config::new(128, 96);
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
            let denoised = denoised_frame(&frame, 20);
            let active_std = |plane: &[u16]| mean_std(&plane[16 * 128..80 * 128]).1;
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
        let level = NonZeroU8::new(20).unwrap();
        assert!(matches!(
            denoise_frame(crate::simd_backend(), &frame, level, &cancel),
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
            let denoised = denoised_frame(&noisy, 25);
            for (p, size) in sizes.iter().enumerate() {
                let src = &noisy.samples()[p];
                let out = &denoised.samples()[p];
                let (ms, ss) = mean_std(src);
                let (md, sd) = mean_std(out);
                assert!(
                    (ms - md).abs() < 0.25 * scale,
                    "{chroma:?} {bit_depth:?} corr={correlated} p{p}: DC drifted {ms} -> {md}"
                );
                assert!(
                    sd < ss * 0.45,
                    "{chroma:?} {bit_depth:?} corr={correlated} p{p}: noise barely reduced {ss:.2} -> {sd:.2}"
                );
                let w = size.width();
                for (axis, step) in [("horizontal", 1), ("vertical", w)] {
                    let mut groups = [(0.0, 0usize); 2];
                    for (i, &v) in out.iter().enumerate() {
                        let pos = if step == 1 { i % w } else { i / w };
                        if pos != 0 {
                            let d = f64::from(v) - f64::from(out[i - step]);
                            let (sum, n) = &mut groups[usize::from(pos.is_multiple_of(HOP_SIZE))];
                            *sum += d * d;
                            *n += 1;
                        }
                    }
                    let [inner, seam] = groups.map(|(e, n)| (e / n.max(1) as f64).sqrt());
                    assert!(
                        seam <= inner * 1.25 + 0.1 * scale,
                        "{chroma:?} {bit_depth:?} corr={correlated} p{p}: {axis} block seam {seam:.3} vs {inner:.3}"
                    );
                }
            }
        }
    }

    #[test]
    fn edge_adaptive_wiener_preserves_sharp_edges_and_tracks_panning_motion() {
        let tables = Dct16Tables::cached();
        let edge_block: [f32; BLOCK_AREA] =
            core::array::from_fn(|i| if i % BLOCK_SIZE < 8 { 60.0 } else { 196.0 });
        let mut freq = [0.0f32; BLOCK_AREA];
        crate::kernels::encode_simd!(simd => transform_2d(simd, &edge_block, &mut freq, &tables.fwd, &tables.inv));
        let edge_scale = block_wiener_scale(&freq, 255.0 * 36.0);
        assert!(
            edge_scale < 0.65,
            "expected edge protection scale < 0.65, got {edge_scale}"
        );

        for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
            let mut cfg = Config::new(128, 96);
            cfg.bit_depth = bit_depth;
            let shift = bit_depth.bits() - 8;
            let scale = f64::from(1u32 << shift);
            let max = i32::from(bit_depth.max_sample());
            let make_frame = |seed: u32, dx: isize, dy: isize| {
                let mut state = seed | 1;
                let mut y = vec![0u16; 128 * 96];
                for row in 0..96usize {
                    for col in 0..128usize {
                        state ^= state << 13;
                        state ^= state >> 17;
                        state ^= state << 5;
                        let n = ((state % 17) as i32 - 8) << shift;
                        let sx = col as isize - dx;
                        let sy = row as isize - dy;
                        let base = if (36..92).contains(&sx) && (24..72).contains(&sy) {
                            180 << shift
                        } else {
                            80 << shift
                        };
                        y[row * 128 + col] = (base + n).clamp(0, max) as u16;
                    }
                }
                let mid = (128u16) << shift;
                SourceFrame::new(&cfg, 0, [y, vec![mid; 64 * 48], vec![mid; 64 * 48]]).unwrap()
            };
            let f0 = make_frame(0x1111, 0, 0);
            let f1 = make_frame(0x2222, 5, -3);
            let d0 = denoised_frame(&f0, 20);
            let mvs = estimate_block_mvs(&f1.samples()[0], &d0.samples()[0], 128, 96);
            let corner_mv = mvs[8 + 2];
            assert!(
                (corner_mv.0 + 5).abs() <= 1 && (corner_mv.1 - 3).abs() <= 1,
                "{bit_depth:?}: expected pan MV near (-5, 3), got {corner_mv:?}"
            );
            let level = NonZeroU8::new(20).unwrap();
            let d1 = denoise_with_history(
                crate::simd_backend(),
                &f1,
                Some(&d0),
                level,
                &CancelToken::default(),
            )
            .unwrap();
            let y1 = &d1.samples()[0];
            let left_edge = f64::from(y1[44 * 128 + 39]);
            let right_edge = f64::from(y1[44 * 128 + 43]);
            assert!(
                (right_edge - left_edge) > 80.0 * scale,
                "{bit_depth:?}: edge blurred ({left_edge} -> {right_edge})"
            );
            let src_samples = f1.samples();
            let flat_src: Vec<u16> = (0..16)
                .flat_map(|r| &src_samples[0][r * 128..r * 128 + 32])
                .copied()
                .collect();
            let flat_dst: Vec<u16> = (0..16)
                .flat_map(|r| &y1[r * 128..r * 128 + 32])
                .copied()
                .collect();
            assert!(
                mean_std(&flat_dst).1 < mean_std(&flat_src).1 * 0.45,
                "{bit_depth:?}: flat noise not reduced ({} -> {})",
                mean_std(&flat_src).1,
                mean_std(&flat_dst).1
            );
        }
    }
}
