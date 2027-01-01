// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The `global_motion` 2 estimator (§ 5.18.9.1, § 7.13.3.19 block warp).
//!
//! Each textured lookahead block refines its vector on the full-resolution
//! source luma to a quarter sample with the decoder's 8-tap filter
//! (§ 7.13.3.18), which gives one point pair. RANSAC over the pairs keeps the
//! `ROTZOOM` or `AFFINE` model (the two non-identity `GmType` values AV2
//! codes) with the most pairs within [`INLIER_SAMPLES`], requiring at least
//! [`MIN_INLIER_PERCENT`] of the pairs to fit, and least squares refits both
//! types to its inliers. Each fit then descends on the coded `gm_params`
//! lattice: one term at a time moves by a shrinking number of steps while the
//! luma SAD of the decoder's block warp (§ 7.13.3.19) over a grid of 8x8
//! blocks plus lambda times the exact parameter bits drops. A model is kept
//! only when its linear terms move a frame corner by at least
//! [`MIN_CORNER_SAMPLES`] and its quantized pixel cost cuts the best
//! pixel-descended translation (including identity) by at least
//! `1 - MAX_ERROR_RATIO_NUM / MAX_ERROR_RATIO_DEN`.

use crate::write::BitWriter;
use crate::write::global_motion::write_global_param;
use splot_core::simd::SimdBackend;
use splot_recon::{
    BitDepth, PlaneSlice, PreparedWarpPrediction, ReconSample, WarpPredictBlockParams, WarpShear,
};

use crate::frame::{SourceFrame, SourcePlanes};
use crate::global_motion::{
    ALPHA_MAX, ALPHA_STEP, IDENTITY, MIN_CORNER_SAMPLES, MIN_INLIER_PERCENT, MIN_PAIRS, Model,
    PREC, Pair, PairMotion, TRANS_MAX, TRANS_STEP, detect_consensus, draw_stratified, irls_fit,
    linear_motion, quadrant_buckets, quantize, sampler, select_inliers,
};
use crate::kernels::{BlockDims, sad_with};
use crate::lookahead::BlockMotion;

/// RANSAC hypotheses per pair of frames.
const ITERATIONS: usize = 128;
/// The distance, in full-resolution luma samples, within which a pair fits.
const INLIER_SAMPLES: f64 = 1.0;
/// Minimum structure-tensor trace (`Sxx + Syy`) on an 8x8 patch at 8-bit.
const MIN_PATCH_GRAD: f64 = 256.0;
/// Harris cornerness constant `k` (`det(S) - k * trace(S)^2 > 0`).
const CORNER_K: f64 = 0.04;
/// The largest step multiple of the lattice descent.
const DESCENT_START: i32 = 8;
/// The grid of the pixel cost: one 8x8 block per this many luma samples.
const COST_GRID: usize = 16;
/// `REF_SCALE_SHIFT` (§ 3): an unscaled reference.
const UNSCALED: i32 = 1 << 14;
/// Numerator of the maximum quantized cost share (`85 / 100`) relative to the
/// best pixel-descended translation baseline (`zero.min(translation)`).
const MAX_ERROR_RATIO_NUM: u128 = 85;
/// Denominator of [`MAX_ERROR_RATIO_NUM`].
const MAX_ERROR_RATIO_DEN: u128 = 100;

#[derive(Clone, Copy)]
enum PlaneSamples<'a> {
    U8(&'a [u8]),
    U16(&'a [u16]),
}

impl PlaneSamples<'_> {
    #[inline]
    fn at(self, idx: usize) -> u32 {
        match self {
            Self::U8(s) => u32::from(s[idx]),
            Self::U16(s) => u32::from(s[idx]),
        }
    }
    #[inline]
    fn f64_at(self, idx: usize) -> f64 {
        f64::from(self.at(idx))
    }
    #[inline]
    const fn len(self) -> usize {
        match self {
            Self::U8(s) => s.len(),
            Self::U16(s) => s.len(),
        }
    }
}

trait SampleView: ReconSample {
    fn as_samples(slice: &[Self]) -> PlaneSamples<'_>;
}
impl SampleView for u8 {
    fn as_samples(slice: &[Self]) -> PlaneSamples<'_> {
        PlaneSamples::U8(slice)
    }
}
impl SampleView for u16 {
    fn as_samples(slice: &[Self]) -> PlaneSamples<'_> {
        PlaneSamples::U16(slice)
    }
}

/// The packed luma of the current and the reference source frames.
struct LumaPair<'a, T> {
    backend: SimdBackend,
    current: &'a [T],
    reference: &'a [T],
    width: usize,
    height: usize,
    bit_depth: BitDepth,
}

impl<'a, T: SampleView> LumaPair<'a, T> {
    /// The pair of `current`, whose luma is `luma`, and `reference`.
    fn new(
        backend: SimdBackend,
        luma: &'a [T],
        current: &SourceFrame,
        reference: &'a SourceFrame,
    ) -> Option<Self> {
        let size = current.plane_sizes()[0];
        Some(Self {
            backend,
            current: luma,
            reference: reference.planes_of()?[0].0,
            width: size.width(),
            height: size.height(),
            bit_depth: current.bit_depth(),
        })
    }

    fn samples(&self) -> (PlaneSamples<'a>, PlaneSamples<'a>) {
        (T::as_samples(self.current), T::as_samples(self.reference))
    }

    fn sad(&self, src: &[T], other: (&[T], usize), dims: BlockDims) -> u64 {
        u64::from(sad_with(Some(self.backend), (src, self.width), other, dims))
    }
}

/// The kept [`PairMotion`] (`gm_params` and `turns`) of `(current, reference)`
/// from stratified corner features, pyramidal Gauss-Newton alignment,
/// stratified RANSAC + Huber IRLS, global Gauss-Newton, and predictive lattice
/// descent weighing bits against `pred_bases` by `sad_per_bit` (Q8).
pub(crate) fn estimate(
    backend: SimdBackend,
    (current, reference): (&SourceFrame, &SourceFrame),
    blocks: (&[BlockMotion], &[u32]),
    grid: ((usize, usize), usize),
    (pred_bases, sad_per_bit, seed): (&[[i32; 6]], u64, u64),
) -> Option<PairMotion> {
    match current.planes() {
        SourcePlanes::Eight([(luma, _), ..]) => {
            let frames = LumaPair::new(backend, luma, current, reference)?;
            estimate_pair(&frames, blocks, grid, (pred_bases, sad_per_bit, seed))
        }
        SourcePlanes::Ten([(luma, _), ..]) => {
            let frames = LumaPair::new(backend, luma, current, reference)?;
            estimate_pair(&frames, blocks, grid, (pred_bases, sad_per_bit, seed))
        }
    }
}

/// [`estimate`] for one sample type.
fn estimate_pair<T: SampleView>(
    frames: &LumaPair<'_, T>,
    (motion, _intra): (&[BlockMotion], &[u32]),
    ((cols, _rows), block): ((usize, usize), usize),
    (pred_bases, sad_per_bit, seed): (&[[i32; 6]], u64, u64),
) -> Option<PairMotion> {
    let (cur_s, ref_s) = frames.samples();
    let pairs = collect_pairs(
        cur_s,
        ref_s,
        (frames.width, frames.height, frames.bit_depth),
        motion,
        (cols, block),
    );
    let (_, turns) = detect_consensus(
        &pairs,
        (frames.width as f64, frames.height as f64),
        INLIER_SAMPLES,
        ITERATIONS,
        seed,
    )
    .unwrap_or((Vec::new(), false));
    let Some(inliers) = ransac(pairs, frames.width, frames.height, seed) else {
        return turns.then_some(PairMotion { model: None, turns });
    };
    let [rotzoom_ls, affine_ls] = irls_fit(&inliers, false, INLIER_SAMPLES)?;
    let max_ls_corner = [rotzoom_ls, affine_ls]
        .into_iter()
        .flatten()
        .map(|m| linear_motion(m, frames.width as f64, frames.height as f64))
        .fold(0.0, f64::max);
    if max_ls_corner < MIN_CORNER_SAMPLES * 0.5 {
        return turns.then_some(PairMotion { model: None, turns });
    }
    let zero = warp_sad(frames, &IDENTITY)?;
    let n = inliers.len() as f64;
    let shift = [2, 3].map(|k| inliers.iter().map(|p| p[k] - p[k - 2]).sum::<f64>() / n);
    let trans_start = quantize([1.0, 0.0, 0.0, 1.0, shift[0], shift[1]])
        .and_then(|params| Some((warp_sad(frames, &params)?, params)))
        .filter(|&(sad, _)| sad < zero)
        .unwrap_or((zero, IDENTITY));
    let (translation, _) = descend_from(trans_start, &[0, 1], true, |p| warp_sad(frames, p));
    let baseline = zero.min(translation);
    let cost = |params: &[i32; 6]| {
        Some(warp_sad(frames, params)? + param_bits(params, pred_bases)? * sad_per_bit / 256)
    };
    let mut seeds: Vec<(bool, [i32; 6])> = Vec::new();
    let mut push_seed = |rz, s| {
        if !seeds.iter().any(|&(_, x)| x == s) {
            seeds.push((rz, s));
        }
    };
    let dims = (frames.width, frames.height, frames.bit_depth);
    for (rotzoom, model_ls) in [(true, rotzoom_ls), (false, affine_ls)] {
        if let Some(ls) = model_ls {
            let gn = refine_model_gn(cur_s, ref_s, dims, &inliers, ls, rotzoom);
            for cand in [Some(ls), gn].into_iter().flatten().filter_map(quantize) {
                push_seed(rotzoom, cand);
            }
        }
    }
    for &prev in pred_bases {
        if prev != IDENTITY && on_lattice(&prev) && WarpShear::new(prev).is_some() {
            push_seed(prev[4] == -prev[3] && prev[5] == prev[2], prev);
        }
    }
    let mut best: Option<(u64, [i32; 6])> = None;
    for (rotzoom, start) in seeds {
        let terms = if rotzoom {
            &[2, 3, 0, 1][..]
        } else {
            &[2, 3, 4, 5, 0, 1][..]
        };
        if let Some(initial) = cost(&start) {
            let (total, params) = descend_from((initial, start), terms, rotzoom, cost);
            if corner_motion(&params, frames.width, frames.height) >= MIN_CORNER_SAMPLES
                && u128::from(total) * MAX_ERROR_RATIO_DEN
                    <= u128::from(baseline) * MAX_ERROR_RATIO_NUM
                && best.is_none_or(|(least, _)| total < least)
            {
                best = Some((total, params));
            }
        }
    }
    let model = best.map(|(_, params)| params);
    (model.is_some() || turns).then_some(PairMotion {
        model,
        turns: model.is_some() || turns,
    })
}

/// Bit-depth scale factor `1 << (2 * (bd - 8))` (`1.0` at 8-bit, `16.0` at 10-bit).
#[inline]
fn bd_variance_scale(bit_depth: BitDepth) -> f64 {
    f64::from(1u32 << (2 * u32::from(bit_depth.bits().saturating_sub(8))))
}

/// Collects subpixel point pairs from structure-tensor corner patches using
/// coarse-to-fine (`2x -> 1x`) damped 2x2 Gauss-Newton patch alignment.
#[inline(never)]
fn collect_pairs(
    cur: PlaneSamples<'_>,
    reference: PlaneSamples<'_>,
    (width, height, bit_depth): (usize, usize, BitDepth),
    motion: &[BlockMotion],
    (cols, block): (usize, usize),
) -> Vec<Pair> {
    if width < 12 || height < 12 {
        return Vec::new();
    }
    let half_cur = downsample_2x(cur, width, height);
    let half_ref = downsample_2x(reference, width, height);
    let (half_cur_s, half_ref_s) = (PlaneSamples::U16(&half_cur), PlaneSamples::U16(&half_ref));
    let (hw, hh) = (width / 2, height / 2);
    let scale = f64::from((block / crate::lookahead::BLOCK) as i32);
    let bd_scale = bd_variance_scale(bit_depth);
    let step = if width * height > 320 * 240 {
        block.max(8)
    } else {
        (block / 2).max(8)
    };
    let mut pairs = Vec::new();
    for y in (1..height.saturating_sub(9)).step_by(step) {
        for x in (1..width.saturating_sub(9)).step_by(step) {
            let Some([sxx, sxy, syy]) = structure_tensor_8x8(cur, width, x, y) else {
                continue;
            };
            let (trace, det) = (sxx + syy, sxx * syy - sxy * sxy);
            if trace < MIN_PATCH_GRAD * bd_scale || det - CORNER_K * trace * trace <= 0.0 {
                continue;
            }
            let block_idx = (y / block.max(1)) * cols + (x / block.max(1));
            let look_mv = motion.get(block_idx).map_or((0.0, 0.0), |m| {
                (f64::from(m.mv.0) * scale, f64::from(m.mv.1) * scale)
            });
            let (hx, hy) = (x / 2, y / 2);
            let seed_half = (look_mv.0 * 0.5, look_mv.1 * 0.5);
            let half_ssd = |v| patch_ssd_f64(half_cur_s, hw, half_ref_s, (hw, hh), (hx, hy, 4), v);
            let half_v = if hw >= 6 && hh >= 6 && hx >= 1 && hy >= 1 {
                let zero_better = half_ssd((0.0, 0.0)) < half_ssd(seed_half);
                let init = if seed_half != (0.0, 0.0) && zero_better {
                    (0.0, 0.0)
                } else {
                    seed_half
                };
                align_patch_gn(
                    (half_cur_s, hw),
                    (half_ref_s, (hw, hh)),
                    (hx, hy, 4),
                    init,
                    32.0 * bd_scale,
                )
            } else {
                seed_half
            };
            let (vx, vy) = align_patch_gn(
                (cur, width),
                (reference, (width, height)),
                (x, y, 8),
                (half_v.0 * 2.0, half_v.1 * 2.0),
                64.0 * bd_scale,
            );
            let (cx, cy) = (x as f64 + 4.0, y as f64 + 4.0);
            pairs.push([cx, cy, cx + vx, cy + vy]);
        }
    }
    pairs
}

#[inline]
fn luma_grad(plane: PlaneSamples<'_>, stride: usize, x: usize, y: usize) -> (f64, f64) {
    let row = y * stride + x;
    (
        0.5 * (plane.f64_at(row + 1) - plane.f64_at(row - 1)),
        0.5 * (plane.f64_at(row + stride) - plane.f64_at(row - stride)),
    )
}

#[inline(never)]
fn downsample_2x(plane: PlaneSamples<'_>, w: usize, h: usize) -> Vec<u16> {
    let (hw, hh) = (w / 2, h / 2);
    (0..hh)
        .flat_map(|y| {
            let (r0, r1) = (2 * y * w, (2 * y + 1) * w);
            (0..hw).map(move |x| {
                let s = plane.at(r0 + 2 * x)
                    + plane.at(r0 + 2 * x + 1)
                    + plane.at(r1 + 2 * x)
                    + plane.at(r1 + 2 * x + 1);
                ((s + 2) >> 2) as u16
            })
        })
        .collect()
}

fn structure_tensor_8x8(
    plane: PlaneSamples<'_>,
    stride: usize,
    x0: usize,
    y0: usize,
) -> Option<[f64; 3]> {
    if y0 == 0 || (y0 + 8) * stride + x0 + 9 >= plane.len() {
        return None;
    }
    let (mut sxx, mut sxy, mut syy) = (0.0, 0.0, 0.0);
    for dy in 0..8 {
        for dx in 0..8 {
            let (ix, iy) = luma_grad(plane, stride, x0 + dx, y0 + dy);
            (sxx, sxy, syy) = (sxx + ix * ix, sxy + ix * iy, syy + iy * iy);
        }
    }
    Some([sxx, sxy, syy])
}

#[inline]
fn sample_bilinear(plane: PlaneSamples<'_>, (w, h): (usize, usize), x: f64, y: f64) -> Option<f64> {
    if x < 0.0 || y < 0.0 || x > (w.saturating_sub(2)) as f64 || y > (h.saturating_sub(2)) as f64 {
        return None;
    }
    let (xi, yi) = (x.floor() as usize, y.floor() as usize);
    let (fx, fy) = (x - xi as f64, y - yi as f64);
    let idx = yi * w + xi;
    let [p00, p10, p01, p11] = [
        plane.f64_at(idx),
        plane.f64_at(idx + 1),
        plane.f64_at(idx + w),
        plane.f64_at(idx + w + 1),
    ];
    Some((1.0 - fy) * ((1.0 - fx) * p00 + fx * p10) + fy * ((1.0 - fx) * p01 + fx * p11))
}

fn patch_ssd_f64(
    cur: PlaneSamples<'_>,
    cur_stride: usize,
    ref_p: PlaneSamples<'_>,
    ref_dims: (usize, usize),
    (x0, y0, side): (usize, usize, usize),
    (vx, vy): (f64, f64),
) -> Option<f64> {
    let mut ssd = 0.0;
    for dy in 0..side {
        for dx in 0..side {
            let r_val = sample_bilinear(
                ref_p,
                ref_dims,
                (x0 + dx) as f64 + vx,
                (y0 + dy) as f64 + vy,
            )?;
            let err = r_val - cur.f64_at((y0 + dy) * cur_stride + (x0 + dx));
            ssd += err * err;
        }
    }
    Some(ssd)
}

#[inline(never)]
fn align_patch_gn(
    (cur, cur_stride): (PlaneSamples<'_>, usize),
    (ref_p, ref_dims): (PlaneSamples<'_>, (usize, usize)),
    (x0, y0, side): (usize, usize, usize),
    init: (f64, f64),
    damping: f64,
) -> (f64, f64) {
    let (mut vx, mut vy) = init;
    let Some(mut best_ssd) =
        patch_ssd_f64(cur, cur_stride, ref_p, ref_dims, (x0, y0, side), (vx, vy))
    else {
        return init;
    };
    let cur_h = cur.len() / cur_stride;
    for _ in 0..4 {
        let (mut sxx, mut sxy, mut syy, mut gx, mut gy) = (damping, 0.0, damping, 0.0, 0.0);
        let mut ok = true;
        'rows: for dy in 0..side {
            let py = y0 + dy;
            if py == 0 || py + 1 >= cur_h {
                ok = false;
                break;
            }
            for dx in 0..side {
                let px = x0 + dx;
                if px == 0 || px + 1 >= cur_stride {
                    ok = false;
                    break 'rows;
                }
                let Some(r_val) = sample_bilinear(ref_p, ref_dims, px as f64 + vx, py as f64 + vy)
                else {
                    ok = false;
                    break 'rows;
                };
                let err = r_val - cur.f64_at(py * cur_stride + px);
                let (ix, iy) = luma_grad(cur, cur_stride, px, py);
                (sxx, sxy, syy) = (sxx + ix * ix, sxy + ix * iy, syy + iy * iy);
                (gx, gy) = (gx + ix * err, gy + iy * err);
            }
        }
        let det = sxx * syy - sxy * sxy;
        if !ok || det <= 1e-6 {
            break;
        }
        let dvx = (-(syy * gx - sxy * gy) / det).clamp(-1.5, 1.5);
        let dvy = (-(-sxy * gx + sxx * gy) / det).clamp(-1.5, 1.5);
        if dvx.hypot(dvy) < 0.02 {
            break;
        }
        let (nx, ny) = (vx + dvx, vy + dvy);
        let Some(ssd) = patch_ssd_f64(cur, cur_stride, ref_p, ref_dims, (x0, y0, side), (nx, ny))
        else {
            break;
        };
        if ssd >= best_ssd {
            break;
        }
        (vx, vy, best_ssd) = (nx, ny, ssd);
    }
    (vx, vy)
}

/// Damped intensity-domain Gauss-Newton refinement `(J^T J + λI) Δp = -J^T r`
/// over inlier patches before lattice quantization (`4` DOF for `ROTZOOM`,
/// `6` DOF for `AFFINE`).
#[inline(never)]
fn refine_model_gn(
    cur: PlaneSamples<'_>,
    reference: PlaneSamples<'_>,
    (w, h, bit_depth): (usize, usize, BitDepth),
    inliers: &[Pair],
    init: Model,
    rotzoom: bool,
) -> Option<Model> {
    let mut model = init;
    let lambda = 64.0 * bd_variance_scale(bit_depth);
    let (dof, stride) = (if rotzoom { 4 } else { 6 }, (inliers.len() / 48).max(1));
    for _ in 0..3 {
        let (mut hessian, mut grad, mut used) = ([[0.0f64; 6]; 6], [0.0f64; 6], 0usize);
        let [m2, m3, m4, m5, tx, ty] = model;
        for &[cx, cy, ..] in inliers.iter().step_by(stride) {
            let (px0, py0) = (
                (cx as usize).saturating_sub(4),
                (cy as usize).saturating_sub(4),
            );
            if px0 < 1 || py0 < 1 || px0 + 9 >= w || py0 + 9 >= h {
                continue;
            }
            for dy in (0..8).step_by(2) {
                let py = py0 + dy;
                for dx in (0..8).step_by(2) {
                    let (px, xf, yf) = (px0 + dx, (px0 + dx) as f64, py as f64);
                    let Some(r_val) = sample_bilinear(
                        reference,
                        (w, h),
                        m2 * xf + m3 * yf + tx,
                        m4 * xf + m5 * yf + ty,
                    ) else {
                        continue;
                    };
                    let (ix, iy) = luma_grad(cur, w, px, py);
                    let neg_err = cur.f64_at(py * w + px) - r_val;
                    let jac = if rotzoom {
                        [ix * xf + iy * yf, ix * yf - iy * xf, ix, iy, 0.0, 0.0]
                    } else {
                        [ix * xf, ix * yf, iy * xf, iy * yf, ix, iy]
                    };
                    for row in 0..dof {
                        grad[row] += jac[row] * neg_err;
                        for col in 0..dof {
                            hessian[row][col] += jac[row] * jac[col];
                        }
                    }
                    used += 1;
                }
            }
        }
        if used < 32 {
            break;
        }
        for (i, row) in hessian.iter_mut().enumerate().take(dof) {
            row[i] += lambda;
        }
        let [d0, d1, d2, d3, d4, d5] = solve_linear(&mut hessian, &mut grad, dof)?;
        let next = if rotzoom {
            [m2 + d0, m3 + d1, m4 - d1, m5 + d0, tx + d2, ty + d3]
        } else {
            [m2 + d0, m3 + d1, m4 + d2, m5 + d3, tx + d4, ty + d5]
        };
        if (next[4] - tx).hypot(next[5] - ty) > 4.0 {
            break;
        }
        model = next;
    }
    Some(model)
}

/// Solves `a * x = b` for an `n x n` (`n <= 6`) linear system with partial pivoting.
#[inline(never)]
pub(crate) fn solve_linear(a: &mut [[f64; 6]; 6], b: &mut [f64; 6], n: usize) -> Option<[f64; 6]> {
    for i in 0..n {
        let pivot = (i..n).max_by(|&r1, &r2| a[r1][i].abs().total_cmp(&a[r2][i].abs()))?;
        if a[pivot][i].abs() < 1e-9 {
            return None;
        }
        a.swap(i, pivot);
        b.swap(i, pivot);
        let inv = 1.0 / a[i][i];
        for r in (i + 1)..n {
            let factor = a[r][i] * inv;
            for c in i..n {
                a[r][c] -= factor * a[i][c];
            }
            b[r] -= factor * b[i];
        }
    }
    let mut x = [0.0f64; 6];
    for i in (0..n).rev() {
        let sum = b[i] - ((i + 1)..n).map(|c| a[i][c] * x[c]).sum::<f64>();
        x[i] = sum / a[i][i];
    }
    Some(x)
}

/// The luma SAD of the decoder's block warp with `params` over the cost grid;
/// `None` for a model whose shear the decoder refuses.
#[inline(never)]
fn warp_sad<T: SampleView>(frames: &LumaPair<'_, T>, params: &[i32; 6]) -> Option<u64> {
    let shear = WarpShear::new(*params)?;
    let view = PlaneSlice::from_contiguous(frames.reference, frames.width, frames.height).ok()?;
    let block = WarpPredictBlockParams {
        warp_params: *params,
        block_x: 0,
        block_y: 0,
        subsampling_x: 0,
        subsampling_y: 0,
        reference_scale_x: UNSCALED,
        reference_scale_y: UNSCALED,
        first_x: 0,
        first_y: 0,
        last_x: frames.width as i32 - 1,
        last_y: frames.height as i32 - 1,
        bit_depth: frames.bit_depth,
    };
    let warp = PreparedWarpPrediction::with_shear(&block, shear).ok()?;
    let mut predicted = [T::default(); 64];
    let mut sad = 0;
    for y in (0..frames.height.saturating_sub(7)).step_by(COST_GRID) {
        for x in (0..frames.width.saturating_sub(7)).step_by(COST_GRID) {
            warp.predict_clipped_into_with(frames.backend, &view, [x, y, 8, 8], &mut predicted, 8)
                .ok()?;
            sad += frames.sad(
                &frames.current[y * frames.width + x..],
                (&predicted, 8),
                BlockDims::SQUARE_8,
            );
        }
    }
    Some(sad)
}

/// The inliers of the `ROTZOOM` or `AFFINE` hypothesis that most pairs fit;
/// `None` when fewer than [`MIN_PAIRS`] or [`MIN_INLIER_PERCENT`]% of `pairs`
/// agree.
fn ransac(pairs: Vec<Pair>, width: usize, height: usize, seed: u64) -> Option<Vec<Pair>> {
    let mut next = sampler(seed);
    let required = (pairs.len() * MIN_INLIER_PERCENT)
        .div_ceil(100)
        .max(MIN_PAIRS);
    let buckets = quadrant_buckets(&pairs, width as f64, height as f64);
    select_inliers(
        pairs,
        required,
        ITERATIONS,
        |pairs| {
            let [i, j, k] = draw_stratified(pairs, &buckets, 3, &mut next);
            let picked = [pairs[i], pairs[j], pairs[k]];
            [
                crate::global_motion::weighted_least_squares(&picked[..2], None, true)[0],
                crate::global_motion::weighted_least_squares(&picked, None, false)[1],
            ]
        },
        INLIER_SAMPLES,
    )
}

/// The largest frame-corner displacement, in luma samples, produced by the
/// non-translational linear terms of `params` relative to a pure translation.
fn corner_motion(params: &[i32; 6], width: usize, height: usize) -> f64 {
    let [_, _, a, b, c, d] = params.map(|v| f64::from(v) / PREC);
    linear_motion([a, b, c, d, 0.0, 0.0], width as f64, height as f64)
}

/// The coordinate descent of `start` over `terms` on the coded lattice under
/// `cost`, returning the lowest `(cost, params)`; `ROTZOOM` moves its tied
/// linear terms together.
fn descend_from(
    mut best: (u64, [i32; 6]),
    terms: &[usize],
    rotzoom: bool,
    cost: impl Fn(&[i32; 6]) -> Option<u64>,
) -> (u64, [i32; 6]) {
    let mut multiple = DESCENT_START;
    while multiple >= 1 {
        let mut moved = true;
        while moved {
            moved = false;
            for &term in terms {
                for sign in [-1, 1] {
                    let mut params = best.1;
                    let step = if term < 2 { TRANS_STEP } else { ALPHA_STEP };
                    params[term] += sign * multiple * step;
                    if rotzoom {
                        (params[4], params[5]) = (-params[3], params[2]);
                    }
                    if !on_lattice(&params) {
                        continue;
                    }
                    if let Some(total) = cost(&params)
                        && total < best.0
                    {
                        (best, moved) = ((total, params), true);
                    }
                }
            }
        }
        multiple /= 2;
    }
    best
}

/// Whether every term of `params` lies within its coded range.
fn on_lattice(params: &[i32; 6]) -> bool {
    params.iter().enumerate().all(|(i, &value)| {
        let (step, max) = if i < 2 {
            (TRANS_STEP, TRANS_MAX)
        } else {
            (ALPHA_STEP, ALPHA_MAX)
        };
        let offset = if i % 3 == 2 { value - (1 << 16) } else { value };
        (offset / step).abs() <= max
    })
}

/// The minimum bits of `is_global`, `is_rot_zoom` and the coded terms of
/// `params` against any legal `PrevGmParams` in `pred_bases` (§ 5.18.9.1,
/// § 5.18.9.2).
fn param_bits(params: &[i32; 6], pred_bases: &[[i32; 6]]) -> Option<u64> {
    let rotzoom = params[4] == -params[3] && params[5] == params[2];
    let terms = if rotzoom {
        &[2, 3, 0, 1][..]
    } else {
        &[2, 3, 4, 5, 0, 1][..]
    };
    let bases = if pred_bases.is_empty() {
        &[IDENTITY][..]
    } else {
        pred_bases
    };
    let mut min_bits: Option<u64> = None;
    for prev in bases {
        let mut writer = BitWriter::new();
        for &term in terms {
            write_global_param(&mut writer, term, prev[term], params[term]).ok()?;
        }
        let len = writer.bit_len() + 2;
        min_bits = Some(min_bits.map_or(len, |m| m.min(len)));
    }
    min_bits
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A smooth texture warped by `params` about the frame: the current frame
    /// samples the reference at the model position.
    fn warped(width: usize, height: usize, params: [f64; 6]) -> (Vec<u16>, Vec<u16>) {
        let texture = |x: f64, y: f64| {
            let wave = |t: f64, period: f64| (t.rem_euclid(period) - period / 2.0).abs();
            (wave(x, 37.0) * 3.0 + wave(y, 29.0) * 4.0 + wave(x + y, 53.0) * 2.0) as u16
        };
        let reference = (0..width * height)
            .map(|i| texture((i % width) as f64, (i / width) as f64))
            .collect();
        let current = (0..width * height)
            .map(|i| {
                let (x, y) = ((i % width) as f64, (i / width) as f64);
                let [m2, m3, m4, m5, tx, ty] = params;
                texture(m2 * x + m3 * y + tx, m4 * x + m5 * y + ty)
            })
            .collect();
        (current, reference)
    }

    fn lookahead_vectors(params: [f64; 6], (cols, rows): (usize, usize)) -> Vec<BlockMotion> {
        let [m2, m3, m4, m5, tx, ty] = params;
        (0..cols * rows)
            .map(|i| {
                let (x, y) = ((i % cols * 16 + 8) as f64, (i / cols * 16 + 8) as f64);
                let (u, v) = (m2 * x + m3 * y + tx, m4 * x + m5 * y + ty);
                BlockMotion {
                    cost: 0,
                    error: 0,
                    mv: (
                        ((u - x) / 2.0).round() as i32,
                        ((v - y) / 2.0).round() as i32,
                    ),
                }
            })
            .collect()
    }

    fn run_grid(
        current: &[u16],
        reference: &[u16],
        motion: &[BlockMotion],
        sad_per_bit: u64,
        seed: u64,
    ) -> Option<[i32; 6]> {
        fn model<T: SampleView>(
            current: &[T],
            reference: &[T],
            motion: &[BlockMotion],
            search: (u64, u64),
        ) -> Option<[i32; 6]> {
            let frames = LumaPair {
                backend: crate::test_simd_backend(),
                current,
                reference,
                width: 256,
                height: 192,
                bit_depth: BitDepth::Eight,
            };
            estimate_pair(
                &frames,
                (motion, &[1000; 16 * 12][..]),
                ((16, 12), 16),
                (&[IDENTITY], search.0, search.1),
            )
            .and_then(|pm| pm.model)
        }
        let search = (sad_per_bit, seed);
        let wide = model(current, reference, motion, search);
        let [cur_u8, ref_u8] =
            [current, reference].map(|p| p.iter().map(|&v| v as u8).collect::<Vec<_>>());
        assert_eq!(model(&cur_u8, &ref_u8, motion, search), wide);
        wide
    }

    #[test]
    fn warp_cost_reads_complete_cells_at_frame_stride() {
        for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
            let p = bit_depth.max_sample();
            let current: Vec<_> = (0..25 * 24).map(|i| (i * 13) & p).collect();
            let reference = [p; 25 * 24];
            let frames = LumaPair {
                backend: crate::test_simd_backend(),
                current: &current,
                reference: &reference,
                width: 25,
                height: 24,
                bit_depth,
            };
            let sad = current
                .iter()
                .enumerate()
                .filter(|(i, _)| i % 25 % 16 < 8 && i / 25 % 16 < 8)
                .map(|(_, &v)| u64::from(p - v))
                .sum();
            assert_eq!(warp_sad(&frames, &IDENTITY), Some(sad));
            assert_eq!(
                warp_sad(&frames, &[8192, -24576, 66560, -512, 512, 66560]),
                Some(sad)
            );
            assert_eq!(warp_sad(&frames, &[0; 6]), None);
            if bit_depth == BitDepth::Eight {
                let c8: Vec<u8> = current.iter().map(|&v| v as u8).collect();
                let r8 = [u8::MAX; 25 * 24];
                let f8 = LumaPair {
                    backend: frames.backend,
                    current: &c8,
                    reference: &r8,
                    width: 25,
                    height: 24,
                    bit_depth,
                };
                assert_eq!(warp_sad(&f8, &IDENTITY), Some(sad));
            }
        }
    }

    fn run(params: [f64; 6]) -> Option<[i32; 6]> {
        let (width, height, cols, rows) = (256, 192, 16, 12);
        let (current, reference) = warped(width, height, params);
        let motion = lookahead_vectors(params, (cols, rows));
        run_grid(&current, &reference, &motion, 64, 3)
    }

    /// A zoom with a rotation and a shear gives back an `AFFINE` model within
    /// two coded steps of each term.
    #[test]
    fn the_estimator_recovers_an_affine_model() {
        let p = [
            1.0 + 1.0 / 64.0,
            1.0 / 128.0,
            -1.0 / 96.0,
            1.0 - 1.0 / 80.0,
            2.25,
            -1.5,
        ];
        let (found, want) = (run(p).unwrap(), quantize(p).unwrap());
        for term in 2..6 {
            assert!(
                (found[term] - want[term]).abs() <= 2 * ALPHA_STEP,
                "{found:?}"
            );
        }
        assert!(found[4] != -found[3], "{found:?} is no AFFINE model");
    }

    #[test]
    fn a_translation_codes_no_model() {
        assert_eq!(run([1.0, 0.0, 0.0, 1.0, 3.25, -2.5]), None);
    }

    #[test]
    fn recovers_rotzoom_with_foreground_outliers() {
        let (w, h, cols, rows) = (256, 192, 16, 12);
        let p = [
            1.0 + 1.0 / 64.0,
            1.0 / 128.0,
            -1.0 / 128.0,
            1.0 + 1.0 / 64.0,
            -2.0,
            -1.5,
        ];
        let (mut current, reference) = warped(w, h, p);
        for y in 40..152 {
            current[y * w + 64..y * w + 192].copy_from_slice(&reference[y * w + 64..y * w + 192]);
        }
        let mut motion = lookahead_vectors(p, (cols, rows));
        for row in 3..9 {
            for col in 4..12 {
                motion[row * cols + col].mv = (0, 0);
            }
        }
        let found = run_grid(&current, &reference, &motion, 3045, 3).unwrap();
        assert!(corner_motion(&found, w, h) >= MIN_CORNER_SAMPLES);
        assert_eq!((found[4], found[5]), (-found[3], found[2]), "{found:?}");
        let want = quantize(p).unwrap();
        for term in 2..6 {
            assert!(
                (found[term] - want[term]).abs() <= 4 * ALPHA_STEP,
                "{found:?}"
            );
        }
    }

    /// Sub-pixel warps below `MIN_CORNER_SAMPLES`, low-inlier (< 50%) partial
    /// warps, and split-band panning parallax are rejected back to identity.
    #[test]
    fn rejects_subpixel_warps_low_inlier_coverage_and_parallax_pans() {
        assert_eq!(
            run([1.0 + 1.0 / 512.0, 0.0, 0.0, 1.0 + 1.0 / 512.0, 0.0, 0.0]),
            None
        );
        let (w, h, cols, rows) = (256, 192, 16, 12);
        let zoom = [1.0 + 1.0 / 32.0, 0.0, 0.0, 1.0 + 1.0 / 32.0, -4.0, -3.0];
        let (zoomed, reference) = warped(w, h, zoom);
        let partial: Vec<u16> = zoomed[..w * 64]
            .iter()
            .chain(&reference[w * 64..])
            .copied()
            .collect();
        let mut motion = lookahead_vectors([1.0, 0.0, 0.0, 1.0, 0.0, 0.0], (cols, rows));
        for row in 4..rows {
            for col in 0..cols {
                motion[row * cols + col].mv = (
                    ((row * 7 + col * 5) % 15) as i32 - 7,
                    ((row * 3 + col * 11) % 13) as i32 - 6,
                );
            }
        }
        let zoom_mv = lookahead_vectors(zoom, (cols, rows));
        motion[..cols * 4].copy_from_slice(&zoom_mv[..cols * 4]);
        assert_eq!(
            run_grid(&partial, &reference, &motion, 3045, 5),
            None,
            "33% inlier must fail"
        );

        let build_pairs = |inlier_count: u32| -> Vec<Pair> {
            (0u32..40)
                .map(|i| {
                    let (x, y) = (f64::from((i % 8) * 32 + 16), f64::from((i / 8) * 32 + 16));
                    if i < inlier_count {
                        [
                            x,
                            y,
                            x * (1.0 + 1.0 / 32.0) - 4.0,
                            y * (1.0 + 1.0 / 32.0) - 3.0,
                        ]
                    } else {
                        let dx = f64::from((i * 19) % 29) - 14.0;
                        [x, y, x + dx, y + f64::from((i * 13) % 27) - 13.0]
                    }
                })
                .collect()
        };
        assert_eq!(ransac(build_pairs(19), w, h, 5), None, "47.5% fails");
        assert_eq!(ransac(build_pairs(20), w, h, 5).map(|v| v.len()), Some(20));

        let (pan_bg, _) = warped(w, h, [1.0, 0.0, 0.0, 1.0, 3.0, 0.0]);
        let (pan_fg, _) = warped(w, h, [1.0, 0.0, 0.0, 1.0, 7.0, 0.0]);
        let mut parallax = pan_bg;
        for y in 0..h {
            for x in (0..w).filter(|&x| (x / 32) % 2 == 1) {
                parallax[y * w + x] = pan_fg[y * w + x];
            }
        }
        let mut pan_mv = lookahead_vectors([1.0, 0.0, 0.0, 1.0, 3.0, 0.0], (cols, rows));
        let fg_mv = lookahead_vectors([1.0, 0.0, 0.0, 1.0, 7.0, 0.0], (cols, rows));
        for row in 0..rows {
            for col in (0..cols).filter(|&c| (c / 2) % 2 == 1) {
                pan_mv[row * cols + col] = fg_mv[row * cols + col];
            }
        }
        assert_eq!(run_grid(&parallax, &reference, &pan_mv, 3045, 9), None);
    }
}
