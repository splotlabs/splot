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
use fearless_simd::{
    Select as _, Simd, SimdBase as _, SimdCombine as _, SimdCvtFloat as _, SimdFloat as _,
    SimdInt as _, SimdMask as _, SimdWiden as _, f32x4, f32x8, f64x4, i32x4,
};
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
use crate::kernels::{
    BlockDims, encode_simd, gradient_products, load_as_u32, motion::half_row, sad_with,
};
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

/// The packed luma of the current and the reference source frames.
struct LumaPair<'a, T> {
    backend: SimdBackend,
    current: &'a [T],
    reference: &'a [T],
    width: usize,
    height: usize,
    bit_depth: BitDepth,
}

impl<'a, T: ReconSample> LumaPair<'a, T> {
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
fn estimate_pair<T: ReconSample>(
    frames: &LumaPair<'_, T>,
    (motion, _intra): (&[BlockMotion], &[u32]),
    ((cols, _rows), block): ((usize, usize), usize),
    (pred_bases, sad_per_bit, seed): (&[[i32; 6]], u64, u64),
) -> Option<PairMotion> {
    let pairs = collect_pairs(
        frames.backend,
        frames.current,
        frames.reference,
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
            let gn = refine_model_gn(
                frames.backend,
                frames.current,
                frames.reference,
                dims,
                &inliers,
                ls,
                rotzoom,
            );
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

#[expect(
    clippy::inline_always,
    reason = "keeps the load in the caller's target-feature scope"
)]
#[inline(always)]
fn samples4_f64<S: Simd, T: ReconSample>(simd: S, vals: [T; 4]) -> f64x4<S> {
    let ints = i32x4::load_array(simd, vals.map(|v| i32::from(v.to_u16())));
    f32x4::float_from(ints)
        .combine(f32x4::splat(simd, 0.0))
        .widen()
        .0
}

#[expect(
    clippy::inline_always,
    reason = "keeps the load in the caller's target-feature scope"
)]
#[inline(always)]
fn load_row_f64<S: Simd, T: ReconSample>(simd: S, row: &[T], out: &mut [f64x4<S>]) {
    if out.len() == 2 {
        let (lo, hi) = f32x8::float_from(load_as_u32(simd, row).cast_signed()).widen();
        out[0] = lo;
        out[1] = hi;
    } else {
        for (i, dst) in out.iter_mut().enumerate() {
            *dst = samples4_f64(simd, row[4 * i..].as_chunks::<4>().0[0]);
        }
    }
}

#[expect(
    clippy::inline_always,
    reason = "keeps the load in the caller's target-feature scope"
)]
#[inline(always)]
fn load4_step2_f64<S: Simd, T: ReconSample>(simd: S, row: &[T]) -> f64x4<S> {
    let c = row.as_chunks::<7>().0[0];
    samples4_f64(simd, [c[0], c[2], c[4], c[6]])
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn h_interp_row<S: Simd, T: ReconSample>(
    simd: S,
    row: &[T],
    w0x: f64x4<S>,
    w1x: f64x4<S>,
    out: &mut [f64x4<S>],
) {
    let zero = f64x4::splat(simd, 0.0);
    let (mut left, mut right) = ([zero; 2], [zero; 2]);
    let n = out.len();
    load_row_f64(simd, row, &mut left[..n]);
    load_row_f64(simd, &row[1..], &mut right[..n]);
    for i in 0..n {
        out[i] = w0x * left[i] + w1x * right[i];
    }
}

fn bilinear_patch_origin(
    (rw, rh): (usize, usize),
    ref_len: usize,
    (x0, y0, side): (usize, usize, usize),
    (vx, vy): (f64, f64),
) -> Option<(usize, usize, f64, f64)> {
    if side == 0 || rw < side + 1 || rh < side + 1 || ref_len < rw.saturating_mul(rh) {
        return None;
    }
    if !vx.is_finite() || !vy.is_finite() {
        return None;
    }
    let (x_min, y_min) = (x0 as f64 + vx, y0 as f64 + vy);
    let (x_max, y_max) = ((x0 + side - 1) as f64 + vx, (y0 + side - 1) as f64 + vy);
    if x_min < 0.0 || y_min < 0.0 || x_max > (rw - 2) as f64 || y_max > (rh - 2) as f64 {
        return None;
    }
    let (rx0, ry0) = (x_min.floor() as usize, y_min.floor() as usize);
    if rx0 + side >= rw || ry0 + side >= rh {
        return None;
    }
    Some((rx0, ry0, x_min - rx0 as f64, y_min - ry0 as f64))
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn visit_bilinear_patch<S: Simd, T: ReconSample>(
    simd: S,
    ref_p: &[T],
    (rw, rh): (usize, usize),
    (x0, y0, side): (usize, usize, usize),
    v: (f64, f64),
    mut on_row: impl FnMut(usize, &[f64x4<S>]),
) -> Option<()> {
    let (rx0, ry0, fx, fy) = bilinear_patch_origin((rw, rh), ref_p.len(), (x0, y0, side), v)?;
    let chunks = side / 4;
    let zero = f64x4::splat(simd, 0.0);
    let (w0x, w1x) = (f64x4::splat(simd, 1.0 - fx), f64x4::splat(simd, fx));
    let (w0y, w1y) = (f64x4::splat(simd, 1.0 - fy), f64x4::splat(simd, fy));
    let (mut prev, mut next, mut row) = ([zero; 2], [zero; 2], [zero; 2]);
    for dy in 0..=side {
        h_interp_row(
            simd,
            &ref_p[(ry0 + dy) * rw + rx0..],
            w0x,
            w1x,
            &mut next[..chunks],
        );
        if dy > 0 {
            for k in 0..chunks {
                row[k] = w0y * prev[k] + w1y * next[k];
            }
            on_row(dy - 1, &row[..chunks]);
        }
        prev = next;
    }
    Some(())
}

/// Collects subpixel point pairs from structure-tensor corner patches using
/// coarse-to-fine (`2x -> 1x`) damped 2x2 Gauss-Newton patch alignment.
#[inline(never)]
fn collect_pairs<T: ReconSample>(
    backend: SimdBackend,
    cur: &[T],
    reference: &[T],
    (width, height, bit_depth): (usize, usize, BitDepth),
    motion: &[BlockMotion],
    (cols, block): (usize, usize),
) -> Vec<Pair> {
    if width < 12 || height < 12 {
        return Vec::new();
    }
    let half_cur = downsample_2x(backend, cur, width, height);
    let half_ref = downsample_2x(backend, reference, width, height);
    let (hw, hh) = (width / 2, height / 2);
    let scale = f64::from((block / crate::lookahead::BLOCK) as i32);
    let bd_scale = bd_variance_scale(bit_depth);
    let step = if width * height > 320 * 240 {
        block.max(8)
    } else {
        (block / 2).max(8)
    };
    let mut pairs = Vec::new();
    encode_simd!(Some(backend), simd => {
        for y in (1..height.saturating_sub(9)).step_by(step) {
            for x in (1..width.saturating_sub(9)).step_by(step) {
                let Some([sxx, sxy, syy]) = structure_tensor_8x8(backend, cur, width, x, y) else {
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
                let mut v = seed_half;
                let has_half = hw >= 6 && hh >= 6 && hx >= 1 && hy >= 1;
                if has_half && seed_half != (0.0, 0.0) {
                    let mut ssds = [None; 2];
                    for (slot, cand) in ssds.iter_mut().zip([(0.0, 0.0), seed_half]) {
                        *slot = patch_ssd_f64(
                            simd,
                            &half_cur,
                            hw,
                            &half_ref,
                            (hw, hh),
                            (hx, hy, 4),
                            cand,
                        );
                    }
                    if ssds[0] < ssds[1] {
                        v = (0.0, 0.0);
                    }
                }
                for (run, cur_p, ref_p, patch, damping) in [
                    (
                        has_half,
                        (&half_cur[..], hw),
                        (&half_ref[..], (hw, hh)),
                        (hx, hy, 4),
                        32.0 * bd_scale,
                    ),
                    (
                        true,
                        (cur, width),
                        (reference, (width, height)),
                        (x, y, 8),
                        64.0 * bd_scale,
                    ),
                ] {
                    if run {
                        v = align_patch_gn(simd, cur_p, ref_p, patch, v, damping);
                    }
                    if patch.2 == 4 {
                        v = (v.0 * 2.0, v.1 * 2.0);
                    }
                }
                let (cx, cy) = (x as f64 + 4.0, y as f64 + 4.0);
                pairs.push([cx, cy, cx + v.0, cy + v.1]);
            }
        }
    });
    pairs
}

#[inline(never)]
fn downsample_2x<T: ReconSample>(backend: SimdBackend, plane: &[T], w: usize, h: usize) -> Vec<T> {
    let (hw, hh) = (w / 2, h / 2);
    if hw == 0 || hh == 0 || plane.len() < 2 * hh * w {
        return Vec::new();
    }
    let mut out = vec![T::default(); hw * hh];
    encode_simd!(Some(backend), simd => {
        for y in 0..hh {
            half_row(
                simd,
                &plane[2 * y * w..(2 * y + 1) * w],
                &plane[(2 * y + 1) * w..(2 * y + 2) * w],
                &mut out[y * hw..(y + 1) * hw],
            );
        }
    });
    out
}

fn structure_tensor_8x8<T: ReconSample>(
    backend: SimdBackend,
    plane: &[T],
    stride: usize,
    x0: usize,
    y0: usize,
) -> Option<[f64; 3]> {
    if x0 == 0
        || y0 == 0
        || x0 + 9 > stride
        || (y0 + 8).saturating_mul(stride).saturating_add(x0 + 9) >= plane.len()
    {
        return None;
    }
    let [sxx, sxy, syy] = gradient_products(
        backend,
        (&plane[(y0 - 1) * stride + (x0 - 1)..], stride),
        (8, 8),
    );
    Some([0.25 * sxx as f64, 0.25 * (-sxy) as f64, 0.25 * syy as f64])
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn patch_ssd_f64<S: Simd, T: ReconSample>(
    simd: S,
    cur: &[T],
    cur_stride: usize,
    ref_p: &[T],
    ref_dims: (usize, usize),
    (x0, y0, side): (usize, usize, usize),
    v: (f64, f64),
) -> Option<f64> {
    if side == 0 || side > 8 || !side.is_multiple_of(4) || cur_stride == 0 {
        return None;
    }
    if cur.len()
        < (y0 + side - 1)
            .saturating_mul(cur_stride)
            .saturating_add(x0 + side)
    {
        return None;
    }
    let mut ssd = f64x4::splat(simd, 0.0);
    let mut c_row = [ssd; 2];
    visit_bilinear_patch(simd, ref_p, ref_dims, (x0, y0, side), v, |dy, r_row| {
        load_row_f64(
            simd,
            &cur[(y0 + dy) * cur_stride + x0..],
            &mut c_row[..r_row.len()],
        );
        for (&r, &c) in r_row.iter().zip(&c_row[..r_row.len()]) {
            let err = r - c;
            ssd += err * err;
        }
    })?;
    Some(ssd.reduce_sum())
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn align_patch_gn<S: Simd, T: ReconSample>(
    simd: S,
    (cur, cur_stride): (&[T], usize),
    (ref_p, ref_dims): (&[T], (usize, usize)),
    (x0, y0, side): (usize, usize, usize),
    init: (f64, f64),
    damping: f64,
) -> (f64, f64) {
    if side == 0 || side > 8 || !side.is_multiple_of(4) || cur_stride == 0 {
        return init;
    }
    let cur_h = cur.len() / cur_stride;
    if x0 == 0 || y0 == 0 || x0 + side >= cur_stride || y0 + side >= cur_h {
        return init;
    }
    let chunks = side / 4;
    let zero = f64x4::splat(simd, 0.0);
    let half = f64x4::splat(simd, 0.5);
    let mut cur_v = [zero; 16];
    let mut ix_v = [zero; 16];
    let mut iy_v = [zero; 16];
    let (mut v_sxx, mut v_sxy, mut v_syy) = (zero, zero, zero);
    for dy in 0..side {
        let py = y0 + dy;
        let base = dy * chunks;
        let (mut rm, mut rp, mut up, mut dn) = ([zero; 2], [zero; 2], [zero; 2], [zero; 2]);
        load_row_f64(
            simd,
            &cur[py * cur_stride + x0..],
            &mut cur_v[base..base + chunks],
        );
        load_row_f64(simd, &cur[py * cur_stride + x0 - 1..], &mut rm[..chunks]);
        load_row_f64(simd, &cur[py * cur_stride + x0 + 1..], &mut rp[..chunks]);
        load_row_f64(simd, &cur[(py - 1) * cur_stride + x0..], &mut up[..chunks]);
        load_row_f64(simd, &cur[(py + 1) * cur_stride + x0..], &mut dn[..chunks]);
        for k in 0..chunks {
            let ix = half * (rp[k] - rm[k]);
            let iy = half * (dn[k] - up[k]);
            ix_v[base + k] = ix;
            iy_v[base + k] = iy;
            v_sxx += ix * ix;
            v_sxy += ix * iy;
            v_syy += iy * iy;
        }
    }
    let (sxx, sxy, syy) = (
        damping + v_sxx.reduce_sum(),
        v_sxy.reduce_sum(),
        damping + v_syy.reduce_sum(),
    );
    let det = sxx * syy - sxy * sxy;
    if det <= 1e-6 {
        return init;
    }
    let (mut best_v, mut cand, mut best_ssd) = (init, init, f64::INFINITY);
    for iter in 0..=4 {
        let (mut v_ssd, mut v_gx, mut v_gy) = (zero, zero, zero);
        if visit_bilinear_patch(simd, ref_p, ref_dims, (x0, y0, side), cand, |dy, r_row| {
            let base = dy * chunks;
            for (k, &r) in r_row.iter().enumerate() {
                let err = r - cur_v[base + k];
                v_ssd += err * err;
                v_gx += ix_v[base + k] * err;
                v_gy += iy_v[base + k] * err;
            }
        })
        .is_none()
        {
            break;
        }
        let (ssd, gx, gy) = (v_ssd.reduce_sum(), v_gx.reduce_sum(), v_gy.reduce_sum());
        if iter > 0 && ssd >= best_ssd {
            break;
        }
        (best_v, best_ssd) = (cand, ssd);
        if iter == 4 {
            break;
        }
        let dvx = (-(syy * gx - sxy * gy) / det).clamp(-1.5, 1.5);
        let dvy = (-(-sxy * gx + sxx * gy) / det).clamp(-1.5, 1.5);
        if dvx.hypot(dvy) < 0.02 {
            break;
        }
        cand = (best_v.0 + dvx, best_v.1 + dvy);
    }
    best_v
}

/// Damped intensity-domain Gauss-Newton refinement `(J^T J + λI) Δp = -J^T r`
/// over inlier patches before lattice quantization (`4` DOF for `ROTZOOM`,
/// `6` DOF for `AFFINE`).
#[inline(never)]
fn refine_model_gn<T: ReconSample>(
    backend: SimdBackend,
    cur: &[T],
    reference: &[T],
    (w, h, bit_depth): (usize, usize, BitDepth),
    inliers: &[Pair],
    init: Model,
    rotzoom: bool,
) -> Option<Model> {
    if w < 2 || h < 2 || cur.len() < w.saturating_mul(h) || reference.len() < w.saturating_mul(h) {
        return Some(init);
    }
    encode_simd!(Some(backend), simd => {
        let mut model = init;
        let lambda = 64.0 * bd_variance_scale(bit_depth);
        let (dof, stride) = (if rotzoom { 4 } else { 6 }, (inliers.len() / 48).max(1));
        let zero = f64x4::splat(simd, 0.0);
        let one = f64x4::splat(simd, 1.0);
        let half = f64x4::splat(simd, 0.5);
        let lim_x = f64x4::splat(simd, (w - 2) as f64);
        let lim_y = f64x4::splat(simd, (h - 2) as f64);
        let dx_off = f64x4::load_array(simd, [0.0, 2.0, 4.0, 6.0]);
        for _ in 0..3 {
            let (mut v_hess, mut v_grad, mut used) = ([[zero; 6]; 6], [zero; 6], 0usize);
            let [m2, m3, m4, m5, tx, ty] = model;
            let [vm2, vm3, vm4, vm5, vtx, vty] = model.map(|v| f64x4::splat(simd, v));
            for &[cx, cy, ..] in inliers.iter().step_by(stride) {
                let (px0, py0) = (
                    (cx as usize).saturating_sub(4),
                    (cy as usize).saturating_sub(4),
                );
                if px0 < 1 || py0 < 1 || px0 + 9 >= w || py0 + 9 >= h {
                    continue;
                }
                let xf = f64x4::splat(simd, px0 as f64) + dx_off;
                for dy in (0..8).step_by(2) {
                    let py = py0 + dy;
                    let yf = f64x4::splat(simd, py as f64);
                    let wx = vm2 * xf + vm3 * yf + vtx;
                    let wy = vm4 * xf + vm5 * yf + vty;
                    let valid = wx.simd_ge(zero)
                        & wy.simd_ge(zero)
                        & wx.simd_le(lim_x)
                        & wy.simd_le(lim_y);
                    let bits = (valid.to_bitmask() as u8) & 0xF;
                    if bits == 0 {
                        continue;
                    }
                    let (xi, yi) = (wx.floor(), wy.floor());
                    let (fx, fy) = (wx - xi, wy - yi);
                    let (xi_a, yi_a) = (xi.to_array(), yi.to_array());
                    let (mut p00, mut p10, mut p01, mut p11) = ([0.0; 4], [0.0; 4], [0.0; 4], [0.0; 4]);
                    for lane in 0..4 {
                        if (bits >> lane) & 1 != 0 {
                            let idx = yi_a[lane] as usize * w + xi_a[lane] as usize;
                            p00[lane] = f64::from(reference[idx].to_u16());
                            p10[lane] = f64::from(reference[idx + 1].to_u16());
                            p01[lane] = f64::from(reference[idx + w].to_u16());
                            p11[lane] = f64::from(reference[idx + w + 1].to_u16());
                        }
                    }
                    let r_val = (one - fy)
                        * ((one - fx) * f64x4::load_array(simd, p00)
                            + fx * f64x4::load_array(simd, p10))
                        + fy * ((one - fx) * f64x4::load_array(simd, p01)
                            + fx * f64x4::load_array(simd, p11));
                    let c_val = load4_step2_f64(simd, &cur[py * w + px0..]);
                    let ix = valid.select(
                        half * (load4_step2_f64(simd, &cur[py * w + px0 + 1..])
                            - load4_step2_f64(simd, &cur[py * w + px0 - 1..])),
                        zero,
                    );
                    let iy = valid.select(
                        half * (load4_step2_f64(simd, &cur[(py + 1) * w + px0..])
                            - load4_step2_f64(simd, &cur[(py - 1) * w + px0..])),
                        zero,
                    );
                    let neg_err = valid.select(c_val - r_val, zero);
                    let jac = if rotzoom {
                        [ix * xf + iy * yf, ix * yf - iy * xf, ix, iy, zero, zero]
                    } else {
                        [ix * xf, ix * yf, iy * xf, iy * yf, ix, iy]
                    };
                    for row in 0..dof {
                        v_grad[row] += jac[row] * neg_err;
                        for col in row..dof {
                            v_hess[row][col] += jac[row] * jac[col];
                        }
                    }
                    used += bits.count_ones() as usize;
                }
            }
            if used < 32 {
                break;
            }
            let (mut hessian, mut grad) = ([[0.0f64; 6]; 6], [0.0f64; 6]);
            for row in 0..dof {
                grad[row] = v_grad[row].reduce_sum();
                hessian[row][row] = v_hess[row][row].reduce_sum() + lambda;
                for col in (row + 1)..dof {
                    let val = v_hess[row][col].reduce_sum();
                    hessian[row][col] = val;
                    hessian[col][row] = val;
                }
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
    })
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
fn warp_sad<T: ReconSample>(frames: &LumaPair<'_, T>, params: &[i32; 6]) -> Option<u64> {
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
        &mut |pairs| {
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
        fn model<T: ReconSample>(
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

    fn gen_plane<T: ReconSample>(width: usize, height: usize, max: u16, kind: u8) -> Vec<T> {
        let limit = u32::from(max);
        (0..width * height)
            .map(|idx| {
                let (col, row) = (idx % width, idx / width);
                let val = match kind {
                    0 => 0,
                    1 => limit,
                    2 => limit * (((col + row) & 1) as u32),
                    3 => (col as u32 * 7 + row as u32 * 11) % (limit + 1),
                    _ => {
                        ((col as u32 * 37 + row as u32 * 53 + ((col ^ row) as u32) * 19) * 29)
                            % (limit + 1)
                    }
                };
                T::try_from_u16(val as u16).unwrap()
            })
            .collect()
    }

    fn grad_scalar<T: ReconSample>(
        plane: &[T],
        stride: usize,
        col: usize,
        row: usize,
    ) -> (f64, f64) {
        let pos = row * stride + col;
        (
            0.5 * (f64::from(plane[pos + 1].to_u16()) - f64::from(plane[pos - 1].to_u16())),
            0.5 * (f64::from(plane[pos + stride].to_u16())
                - f64::from(plane[pos - stride].to_u16())),
        )
    }

    fn bilinear_scalar<T: ReconSample>(
        plane: &[T],
        (width, height): (usize, usize),
        pos_x: f64,
        pos_y: f64,
    ) -> Option<f64> {
        if !pos_x.is_finite()
            || !pos_y.is_finite()
            || pos_x < 0.0
            || pos_y < 0.0
            || pos_x > (width.saturating_sub(2)) as f64
            || pos_y > (height.saturating_sub(2)) as f64
        {
            return None;
        }
        let (xi, yi) = (pos_x.floor() as usize, pos_y.floor() as usize);
        let (fx, fy) = (pos_x - xi as f64, pos_y - yi as f64);
        let idx = yi * width + xi;
        let [p00, p10, p01, p11] =
            [idx, idx + 1, idx + width, idx + width + 1].map(|at| f64::from(plane[at].to_u16()));
        Some((1.0 - fy) * ((1.0 - fx) * p00 + fx * p10) + fy * ((1.0 - fx) * p01 + fx * p11))
    }

    fn downsample_2x_scalar<T: ReconSample>(plane: &[T], w: usize, h: usize) -> Vec<T> {
        let (hw, hh) = (w / 2, h / 2);
        (0..hh)
            .flat_map(|y| {
                let (r0, r1) = (2 * y * w, (2 * y + 1) * w);
                (0..hw).map(move |x| {
                    let s = u32::from(plane[r0 + 2 * x].to_u16())
                        + u32::from(plane[r0 + 2 * x + 1].to_u16())
                        + u32::from(plane[r1 + 2 * x].to_u16())
                        + u32::from(plane[r1 + 2 * x + 1].to_u16());
                    T::try_from_u16(((s + 2) >> 2) as u16).unwrap()
                })
            })
            .collect()
    }

    fn structure_tensor_scalar<T: ReconSample>(
        plane: &[T],
        stride: usize,
        x0: usize,
        y0: usize,
    ) -> Option<[f64; 3]> {
        if x0 == 0
            || y0 == 0
            || x0 + 9 > stride
            || (y0 + 8).saturating_mul(stride).saturating_add(x0 + 9) >= plane.len()
        {
            return None;
        }
        let (mut sxx, mut sxy, mut syy) = (0.0, 0.0, 0.0);
        for dy in 0..8 {
            for dx in 0..8 {
                let (ix, iy) = grad_scalar(plane, stride, x0 + dx, y0 + dy);
                (sxx, sxy, syy) = (sxx + ix * ix, sxy + ix * iy, syy + iy * iy);
            }
        }
        Some([sxx, sxy, syy])
    }

    fn patch_ssd_scalar<T: ReconSample>(
        cur: &[T],
        cur_stride: usize,
        ref_p: &[T],
        ref_dims: (usize, usize),
        (x0, y0, side): (usize, usize, usize),
        (vx, vy): (f64, f64),
    ) -> Option<f64> {
        let mut ssd = 0.0;
        for dy in 0..side {
            for dx in 0..side {
                let r = bilinear_scalar(
                    ref_p,
                    ref_dims,
                    (x0 + dx) as f64 + vx,
                    (y0 + dy) as f64 + vy,
                )?;
                let err = r - f64::from(cur[(y0 + dy) * cur_stride + (x0 + dx)].to_u16());
                ssd += err * err;
            }
        }
        Some(ssd)
    }

    fn align_patch_gn_scalar<T: ReconSample>(
        (cur, cur_stride): (&[T], usize),
        (ref_p, ref_dims): (&[T], (usize, usize)),
        (x0, y0, side): (usize, usize, usize),
        init: (f64, f64),
        damping: f64,
    ) -> (f64, f64) {
        let (mut vx, mut vy) = init;
        let Some(mut best_ssd) =
            patch_ssd_scalar(cur, cur_stride, ref_p, ref_dims, (x0, y0, side), (vx, vy))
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
                    let Some(r) = bilinear_scalar(ref_p, ref_dims, px as f64 + vx, py as f64 + vy)
                    else {
                        ok = false;
                        break 'rows;
                    };
                    let err = r - f64::from(cur[py * cur_stride + px].to_u16());
                    let (ix, iy) = grad_scalar(cur, cur_stride, px, py);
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
            let Some(ssd) =
                patch_ssd_scalar(cur, cur_stride, ref_p, ref_dims, (x0, y0, side), (nx, ny))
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

    fn refine_model_gn_scalar<T: ReconSample>(
        cur: &[T],
        reference: &[T],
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
                        let Some(r) = bilinear_scalar(
                            reference,
                            (w, h),
                            m2 * xf + m3 * yf + tx,
                            m4 * xf + m5 * yf + ty,
                        ) else {
                            continue;
                        };
                        let (ix, iy) = grad_scalar(cur, w, px, py);
                        let neg_err = f64::from(cur[py * w + px].to_u16()) - r;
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

    fn check_all_search_kernels<T: ReconSample + PartialEq + core::fmt::Debug>(
        max: u16,
        bit_depth: BitDepth,
    ) {
        let backend = crate::test_simd_backend();
        for &(w, h) in &[
            (0, 0),
            (1, 1),
            (2, 2),
            (3, 5),
            (12, 12),
            (17, 15),
            (33, 21),
            (64, 19),
        ] {
            for kind in 0..5 {
                let plane = gen_plane::<T>(w, h, max, kind);
                assert_eq!(
                    downsample_2x(backend, &plane, w, h),
                    downsample_2x_scalar(&plane, w, h),
                    "downsample {w}x{h} kind={kind}"
                );
            }
        }
        let mut saw_nonzero_sxy = false;
        for &(w, h) in &[(12, 12), (17, 15), (25, 21)] {
            for kind in 0..5 {
                let plane = gen_plane::<T>(w, h, max, kind);
                for &(x0, y0) in &[
                    (0, 1),
                    (1, 0),
                    (1, 1),
                    (w - 10, h - 10),
                    (w - 9, 1),
                    (w - 9, h - 9),
                    (w.saturating_sub(8), 1),
                ] {
                    let got = structure_tensor_8x8(backend, &plane, w, x0, y0);
                    let exp = structure_tensor_scalar(&plane, w, x0, y0);
                    assert_eq!(got, exp, "tensor {w}x{h} ({x0},{y0}) kind={kind}");
                    if let Some([_, sxy, _]) = got
                        && sxy != 0.0
                    {
                        saw_nonzero_sxy = true;
                    }
                }
            }
        }
        assert!(saw_nonzero_sxy);

        let (pw, ph) = (19, 17);
        let bd_scale = bd_variance_scale(bit_depth);
        encode_simd!(Some(backend), simd => {
            for kind in 0..5 {
                let ref_p = gen_plane::<T>(pw, ph, max, kind);
                let cur_p = gen_plane::<T>(pw, ph, max, (kind + 3) % 5);
                for &(side, x0, y0, v) in &[
                    (4, 1, 1, (0.0, 0.0)),
                    (4, 1, 1, (0.375, 0.625)),
                    (4, pw - 6, ph - 6, (0.75, 0.5)),
                    (4, pw - 5, ph - 5, (0.0, 0.0)),
                    (4, pw - 5, ph - 5, (0.25, 0.0)),
                    (4, 1, 1, (-1.25, 0.0)),
                    (4, 1, 1, (f64::NAN, 0.0)),
                    (8, 1, 1, (0.0, 0.0)),
                    (8, 2, 2, (0.4, -0.6)),
                    (8, pw - 10, ph - 10, (0.875, 0.75)),
                    (8, pw - 9, ph - 9, (0.0, 0.0)),
                    (8, pw - 9, ph - 9, (0.0, 0.125)),
                ] {
                    let got = patch_ssd_f64(simd, &cur_p, pw, &ref_p, (pw, ph), (x0, y0, side), v);
                    let exp = patch_ssd_scalar(&cur_p, pw, &ref_p, (pw, ph), (x0, y0, side), v);
                    match (got, exp) {
                        (Some(a), Some(b)) => assert!(
                            (a - b).abs() <= 1e-10 * b.abs().max(1.0),
                            "ssd side={side} ({x0},{y0}) v={v:?}: {a} vs {b}"
                        ),
                        (None, None) => {}
                        _ => panic!("ssd mismatch side={side} ({x0},{y0}) v={v:?}: {got:?} vs {exp:?}"),
                    }
                    let got_gn = align_patch_gn(
                        simd,
                        (&cur_p, pw),
                        (&ref_p, (pw, ph)),
                        (x0, y0, side),
                        v,
                        32.0 * bd_scale,
                    );
                    let exp_gn = align_patch_gn_scalar(
                        (&cur_p, pw),
                        (&ref_p, (pw, ph)),
                        (x0, y0, side),
                        v,
                        32.0 * bd_scale,
                    );
                    if got_gn.0.is_finite() {
                        assert!(
                            (got_gn.0 - exp_gn.0).abs() <= 1e-10
                                && (got_gn.1 - exp_gn.1).abs() <= 1e-10,
                            "gn side={side} kind={kind} ({x0},{y0}) v={v:?}: {got_gn:?} vs {exp_gn:?}"
                        );
                    }
                }
            }
        });

        let (rw, rh) = (64, 48);
        let cur = gen_plane::<T>(rw, rh, max, 4);
        let reference = gen_plane::<T>(rw, rh, max, 3);
        let inliers: Vec<Pair> = (0..24)
            .map(|i| {
                let (x, y) = (f64::from((i % 6) * 10 + 6), f64::from((i / 6) * 10 + 6));
                [x, y, x + 0.5, y - 0.25]
            })
            .collect();
        let init = [
            1.0 + 1.0 / 64.0,
            1.0 / 128.0,
            -1.0 / 96.0,
            1.0 - 1.0 / 80.0,
            1.25,
            -0.75,
        ];
        for rotzoom in [true, false] {
            let got = refine_model_gn(
                backend,
                &cur,
                &reference,
                (rw, rh, bit_depth),
                &inliers,
                init,
                rotzoom,
            )
            .unwrap();
            let exp = refine_model_gn_scalar(
                &cur,
                &reference,
                (rw, rh, bit_depth),
                &inliers,
                init,
                rotzoom,
            )
            .unwrap();
            for k in 0..6 {
                assert!(
                    (got[k] - exp[k]).abs() <= 1e-10,
                    "refine_model_gn rotzoom={rotzoom} k={k}: {got:?} vs {exp:?}"
                );
            }
        }

        let (w4k, h4k) = (3840, 2160);
        let mut cur_4k = vec![T::default(); w4k * h4k];
        let mut ref_4k = vec![T::default(); w4k * h4k];
        let inliers_4k: Vec<Pair> = (0..20)
            .map(|i| {
                let x = 200 + (i % 5) * 850;
                let y = 120 + (i / 5) * 600;
                for dy in 0..12 {
                    for dx in 0..12 {
                        let px = x - 6 + dx;
                        let py = y - 6 + dy;
                        let c_val = ((dx * 29 + dy * 47 + i * 13) % usize::from(max + 1)) as u16;
                        let r_val = ((dx * 31 + dy * 43 + i * 17) % usize::from(max + 1)) as u16;
                        cur_4k[py * w4k + px] = T::try_from_u16(c_val).unwrap();
                        ref_4k[py * w4k + px] = T::try_from_u16(r_val).unwrap();
                    }
                }
                [x as f64, y as f64, x as f64 + 0.5, y as f64 - 0.5]
            })
            .collect();
        let init_4k = [
            1.0 + 1.0 / 2048.0,
            -1.0 / 4096.0,
            1.0 / 4096.0,
            1.0 - 1.0 / 2048.0,
            0.25,
            -0.25,
        ];
        for rotzoom in [true, false] {
            let got = refine_model_gn(
                backend,
                &cur_4k,
                &ref_4k,
                (w4k, h4k, bit_depth),
                &inliers_4k,
                init_4k,
                rotzoom,
            )
            .unwrap();
            let exp = refine_model_gn_scalar(
                &cur_4k,
                &ref_4k,
                (w4k, h4k, bit_depth),
                &inliers_4k,
                init_4k,
                rotzoom,
            )
            .unwrap();
            for k in 0..6 {
                assert!(
                    (got[k] - exp[k]).abs() <= 1e-10,
                    "4K refine_model_gn rotzoom={rotzoom} k={k}: {got:?} vs {exp:?}"
                );
            }
        }
    }

    #[test]
    fn simd_kernels_match_scalar_oracles() {
        check_all_search_kernels::<u8>(255, BitDepth::Eight);
        check_all_search_kernels::<u16>(1023, BitDepth::Ten);
    }
}
