// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Global motion of inter frames (§ 5.18.9.1).
//!
//! Each lookahead block that predicts better from a reference than from
//! intra, and has texture, gives a point pair: its centre and that centre
//! moved by its full-sample vector. RANSAC over the pairs keeps the
//! translation or rotation-zoom model with the most pairs within
//! [`INLIER_SAMPLES`] samples, refits it to them by least squares, and keeps
//! it when they are at least [`MIN_INLIER_PERCENT`] of the pairs and its zoom
//! and rotation move a frame corner by at least [`MIN_CORNER_SAMPLES`]
//! against the translation alone: below that, `GLOBALMV` predicts no better
//! than a translational vector. The model goes to the coded lattice as
//! `ROTZOOM` `gm_params`.

#![expect(
    clippy::many_single_char_names,
    reason = "model terms and point coordinates keep their geometric names"
)]

use std::collections::BTreeMap;

use fearless_simd::{Select as _, Simd, SimdBase as _, SimdFloat as _, SimdMask as _, f64x4};
use splot_core::headers::frame::global_motion::base_prediction;
use splot_core::headers::frame::{RESTRICTED_ORDER_HINT, get_relative_dist};

use crate::gop::GopFrame;
use crate::kernels::encode_simd;
use crate::lookahead::{BLOCK, BlockMotion, Lookahead, Sources, nearest};
use crate::rate_control::FrameType;

/// The motion of the `(frame, reference)` pairs of display indices that have a
/// global model or turn.
pub(crate) type GlobalModels = BTreeMap<(u64, u64), PairMotion>;

/// The `(frame, reference)` pairs that level 2 searched, cached by
/// `(sad_per_bit, pred_context_key)`: a frame stays in the plans of several
/// mini-GOPs, and the same search finds the same model whenever both bit weight
/// and predicted-parameter context match.
pub(crate) type SearchedPairs = BTreeMap<(u64, u64), (u64, u64)>;

/// The motion of the content between a frame and a reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PairMotion {
    /// The coded `gm_params` of the global model (`ROTZOOM` or `AFFINE`).
    pub(crate) model: Option<[i32; 6]>,
    /// Whether the content turns or zooms, with or without a model.
    pub(crate) turns: bool,
}

/// Whether the content of frame `display` turns or zooms against a reference.
pub(crate) fn turns(models: &GlobalModels, display: u64) -> bool {
    let mut pairs = models.range((display, 0)..=(display, u64::MAX));
    pairs.any(|(_, pair)| pair.turns)
}

/// RANSAC hypotheses per pair of frames.
const ITERATIONS: usize = 64;
/// The distance, in full-resolution luma samples, within which a pair fits.
const INLIER_SAMPLES: f64 = 1.5;
/// The share of pairs a model must fit.
pub(crate) const MIN_INLIER_PERCENT: usize = 50;
/// The least corner motion, in luma samples, of the zoom and rotation of a
/// kept model.
pub(crate) const MIN_CORNER_SAMPLES: f64 = 1.0;
/// The least pairs that a turn or zoom fits, in percent of those that the best
/// translation fits: a 720p camera pan measures at most 135, turning and
/// zooming video at least 150 in 54 of 58 frames. A corner motion below
/// [`INLIER_SAMPLES`] does not count, as few vectors reach any share by chance.
const MIN_TURN_PERCENT: usize = 150;
/// The pairs a frame needs before any model is trusted.
pub(crate) const MIN_PAIRS: usize = 16;
/// The intra SATD below which a block is too flat for its vector to count.
pub(crate) const MIN_TEXTURE: u32 = 64;
/// `WARPEDMODEL_PREC_BITS` (§ 3).
pub(crate) const PREC: f64 = 65536.0;
/// The coded steps of the scale and rotation terms and of the translation
/// (`GM_ALPHA_PREC_BITS`, `GM_TRANS_PREC_BITS`), in `PREC` units.
pub(crate) const ALPHA_STEP: i32 = 1 << 6;
pub(crate) const TRANS_STEP: i32 = 1 << 13;
/// The coded ranges of those terms, in steps (`GM_ALPHA_MAX`, `GM_TRANS_MAX`).
pub(crate) const ALPHA_MAX: i32 = 511;
pub(crate) const TRANS_MAX: i32 = 16383;

/// The models of the frames of `plan`, in coding order, against their
/// nearest past and future coded frames, or with `level` 2 by
/// [`crate::global_motion_search`] against every coded frame whose source is
/// held, weighing parameter bits by `sad_per_bit` (Q8) and coding context
/// (`predict`, prior coded `GlobalModels`); `coded_before` is the last frame
/// coded before the plan. The motion search reads `sources` and skips pairs
/// already searched with the same `(sad_per_bit, pred_context_key)`.
pub(crate) fn estimate(
    lookahead: &mut Lookahead,
    plan: &[GopFrame],
    (coded_before, level, sad_per_bit, predict): (Option<u64>, u8, u64, bool),
    sources: Sources<'_>,
    prior: &GlobalModels,
    searched: &mut SearchedPairs,
) -> GlobalModels {
    let (cols, rows) = lookahead.grid();
    let block = lookahead.block_luma();
    let mut coded: Vec<u64> = coded_before.into_iter().collect();
    let hints = collect_order_hints(plan, prior);
    let mut models = GlobalModels::new();
    let mut new_pairs = Vec::new();
    for frame in plan {
        let display = frame.display_index;
        if frame.frame_type == FrameType::Key || frame.starts_scene() {
            coded.clear();
        }
        let references: Vec<u64> = if level >= 2 {
            coded.iter().copied().filter(|&d| d != display).collect()
        } else {
            nearest(&coded, display).collect()
        };
        if level >= 2 {
            for reference in references {
                if sources(display).is_some() && sources(reference).is_some() {
                    let pred_bases =
                        prediction_bases(frame, reference, &coded, &hints, prior, predict);
                    let ctx_key = pred_context_hash(predict, &pred_bases);
                    if searched.insert((display, reference), (sad_per_bit, ctx_key))
                        != Some((sad_per_bit, ctx_key))
                    {
                        new_pairs.push((display, reference, pred_bases));
                    }
                }
            }
            coded.push(display);
            continue;
        }
        coded.push(display);
        let Some(intra) = lookahead.intra(display).map(<[u32]>::to_vec) else {
            continue;
        };
        for reference in references {
            let Some(motion) = lookahead.motion(display, reference) else {
                continue;
            };
            let pairs = pairs(motion, &intra, (cols, rows), block);
            let frame_size = ((cols * block) as f64, (rows * block) as f64);
            if let Some(model) = fit(&pairs, frame_size, display ^ reference.rotate_left(32)) {
                models.insert((display, reference), model);
            }
        }
    }
    let lookahead = &*lookahead;
    let found = lookahead.map(new_pairs, |(display, reference, pred_bases)| {
        let pair_motion = crate::global_motion_search::estimate(
            lookahead.backend?,
            (sources(display)?, sources(reference)?),
            (
                &lookahead.motion_blocks_only(display, reference)?,
                lookahead.intra(display)?,
            ),
            ((cols, rows), block),
            (
                &pred_bases,
                sad_per_bit,
                display ^ reference.rotate_left(32),
            ),
        )?;
        Some(((display, reference), pair_motion))
    });
    models.extend(found.into_iter().flatten());
    models
}

/// Maps every frame display index in `plan` (and prior same-scene frames in
/// `prior`) to its AV2 `OrderHint` (`RESTRICTED_ORDER_HINT` when restricted).
fn collect_order_hints(plan: &[GopFrame], prior: &GlobalModels) -> BTreeMap<u64, u32> {
    let mut hints = BTreeMap::new();
    for frame in plan {
        hints.insert(frame.display_index, frame.order_hint);
    }
    if let Some(first) = plan.first()
        && first.order_hint != RESTRICTED_ORDER_HINT
        && let Some(key_display) = first.display_index.checked_sub(u64::from(first.order_hint))
    {
        for &(f, r) in prior.keys() {
            for d in [f, r] {
                if d < first.display_index && !hints.contains_key(&d) {
                    let oh = d
                        .checked_sub(key_display)
                        .and_then(|delta| u32::try_from(delta).ok())
                        .unwrap_or(RESTRICTED_ORDER_HINT);
                    hints.insert(d, oh);
                }
            }
        }
    }
    hints
}

/// Legal `PrevGmParams` predictions (§ 5.18.9.1) for `(frame, reference)`
/// excluding `FrameType::Switch`, `RESTRICTED_OH`, and `!predict`.
fn prediction_bases(
    frame: &GopFrame,
    reference: u64,
    coded: &[u64],
    hints: &BTreeMap<u64, u32>,
    prior: &GlobalModels,
    predict: bool,
) -> Vec<[i32; 6]> {
    let mut bases = vec![IDENTITY];
    if !predict || frame.switch.is_some() || frame.order_hint == RESTRICTED_ORDER_HINT {
        return bases;
    }
    let Some(&ref_hint) = hints
        .get(&reference)
        .filter(|&&oh| oh != RESTRICTED_ORDER_HINT)
    else {
        return bases;
    };
    let hint_i32 = |d| {
        hints
            .get(&d)
            .copied()
            .filter(|&oh| oh != RESTRICTED_ORDER_HINT)
            .and_then(|oh| i32::try_from(oh).ok())
    };
    for &our_display in coded {
        if our_display == frame.display_index {
            continue;
        }
        let Some(our_i32) = hint_i32(our_display) else {
            continue;
        };
        for (&(_, their_display), pair) in prior.range((our_display, 0)..=(our_display, u64::MAX)) {
            let Some(saved_params) = pair.model else {
                continue;
            };
            let Some(their_i32) = hint_i32(their_display) else {
                continue;
            };
            let base_dist = get_relative_dist(our_i32, their_i32);
            if base_dist != 0
                && let Some(pred) =
                    base_prediction(frame.order_hint, ref_hint, (saved_params, base_dist))
                && !bases.contains(&pred)
            {
                bases.push(pred);
                if bases.len() >= 8 {
                    return bases;
                }
            }
        }
    }
    bases
}

fn pred_context_hash(predict: bool, bases: &[[i32; 6]]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64 ^ u64::from(predict);
    for params in bases {
        for &v in params {
            hash = (hash ^ u64::from(v.cast_unsigned())).wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash
}

/// A block centre and where its vector moves it, in luma samples.
pub(crate) type Pair = [f64; 4];

/// The pairs of the textured blocks that predict better from the reference
/// than from intra.
fn pairs(
    motion: &[BlockMotion],
    intra: &[u32],
    (cols, rows): (usize, usize),
    block: usize,
) -> Vec<Pair> {
    let scale = (block / BLOCK) as f64;
    let mut out = Vec::new();
    for row in 0..rows {
        for col in 0..cols {
            let index = row * cols + col;
            let (Some(motion), Some(&intra)) = (motion.get(index), intra.get(index)) else {
                continue;
            };
            if intra < MIN_TEXTURE || motion.cost >= intra {
                continue;
            }
            let x = (col * block) as f64 + block as f64 / 2.0;
            let y = (row * block) as f64 + block as f64 / 2.0;
            let (dx, dy) = (
                f64::from(motion.mv.0) * scale,
                f64::from(motion.mv.1) * scale,
            );
            out.push([x, y, x + dx, y + dy]);
        }
    }
    out
}

/// An affine `[m2, m3, m4, m5, tx, ty]`: `u = m2 x + m3 y + tx`,
/// `v = m4 x + m5 y + ty`.
pub(super) type Model = [f64; 6];

/// `Default_Warp_Params`.
pub(super) const IDENTITY: [i32; 6] = [0, 0, 1 << 16, 0, 0, 1 << 16];

/// The [`GlobalModels`] entry that stratified RANSAC + Huber IRLS over `pairs`
/// of a `(width, height)` frame finds, if any; `seed` makes sampling deterministic.
fn fit(pairs: &[Pair], (width, height): (f64, f64), seed: u64) -> Option<PairMotion> {
    let total = pairs.len();
    let (inliers, turns) =
        detect_consensus(pairs, (width, height), INLIER_SAMPLES, ITERATIONS, seed)?;
    let model = irls_fit(&inliers, true, INLIER_SAMPLES)
        .and_then(|models| models[0])
        .filter(|_| inliers.len() * 100 >= total * MIN_INLIER_PERCENT)
        .filter(|&m| linear_motion(m, width, height) >= MIN_CORNER_SAMPLES)
        .and_then(quantize)
        .filter(|params| *params != IDENTITY);
    (model.is_some() || turns).then_some(PairMotion { model, turns })
}

/// Stratified quadrant consensus detecting `(rotzoom_inliers, turns)` where
/// `turns` compares rotational/zoom inlier consensus against the best pure
/// translation cluster independently of the 50% `MIN_INLIER_PERCENT` threshold.
pub(super) fn detect_consensus(
    pairs: &[Pair],
    (width, height): (f64, f64),
    radius: f64,
    iterations: usize,
    seed: u64,
) -> Option<(Vec<Pair>, bool)> {
    let shift = |[x, y, u, v]: Pair| Some([1.0, 0.0, 0.0, 1.0, u - x, v - y]);
    let buckets = quadrant_buckets(pairs, width, height);
    let mut next = sampler(seed);
    let shifted = select_inliers(
        pairs.to_vec(),
        1,
        iterations,
        &mut |pairs| [shift(pairs[next(pairs.len())]), None],
        radius,
    )?;
    let mut next = sampler(seed);
    let inliers = select_inliers(
        pairs.to_vec(),
        1,
        iterations,
        &mut |pairs| {
            let (p0, p1) = draw_stratified_pair(pairs, &buckets, &mut next);
            [shift(p0), two_point(p0, p1)]
        },
        radius,
    )?;
    let ls = irls_fit(&inliers, true, radius).and_then(|models| models[0]);
    let corner = ls.map_or(0.0, |m| linear_motion(m, width, height));
    let turns = inliers.len() >= MIN_PAIRS
        && corner >= INLIER_SAMPLES
        && inliers.len() * 100 >= shifted.len() * MIN_TURN_PERCENT;
    Some((inliers, turns))
}

/// Buckets `pairs` into four frame quadrants `(right, bottom)` for stratified sampling.
pub(super) fn quadrant_buckets(pairs: &[Pair], width: f64, height: f64) -> [Vec<usize>; 4] {
    let (hx, hy) = (width * 0.5, height * 0.5);
    let mut buckets: [Vec<usize>; 4] = Default::default();
    for (i, &[x, y, ..]) in pairs.iter().enumerate() {
        let q = usize::from(x >= hx) + 2 * usize::from(y >= hy);
        buckets[q].push(i);
    }
    buckets
}

/// Draws up to `k` (`k <= 3`) indices preferring distinct populated quadrants.
pub(super) fn draw_stratified(
    pairs: &[Pair],
    buckets: &[Vec<usize>; 4],
    k: usize,
    next: &mut impl FnMut(usize) -> usize,
) -> [usize; 3] {
    let non_empty: Vec<usize> = (0..4).filter(|&q| !buckets[q].is_empty()).collect();
    let mut picked = [0usize; 3];
    if non_empty.len() >= k {
        let start = next(non_empty.len());
        for (slot, dst) in picked.iter_mut().take(k).enumerate() {
            let q = non_empty[(start + slot) % non_empty.len()];
            *dst = buckets[q][next(buckets[q].len())];
        }
    } else {
        for dst in picked.iter_mut().take(k) {
            *dst = next(pairs.len());
        }
    }
    picked
}

fn draw_stratified_pair(
    pairs: &[Pair],
    buckets: &[Vec<usize>; 4],
    next: &mut impl FnMut(usize) -> usize,
) -> (Pair, Pair) {
    let [i, j, _] = draw_stratified(pairs, buckets, 2, next);
    (pairs[i], pairs[j])
}

struct SoaPairs<'a> {
    chunks: Vec<[[f64; 4]; 4]>,
    tail: &'a [Pair],
}

impl<'a> SoaPairs<'a> {
    fn pack(pairs: &'a [Pair]) -> Self {
        let (groups, tail) = pairs.as_chunks::<4>();
        let chunks = groups
            .iter()
            .map(|g| {
                [
                    [g[0][0], g[1][0], g[2][0], g[3][0]],
                    [g[0][1], g[1][1], g[2][1], g[3][1]],
                    [g[0][2], g[1][2], g[2][2], g[3][2]],
                    [g[0][3], g[1][3], g[2][3], g[3][3]],
                ]
            })
            .collect();
        Self { chunks, tail }
    }
}

fn huber_weights_scalar(&[a, b, c, d, tx, ty]: &Model, pairs: &[Pair], tau: f64, out: &mut [f64]) {
    for (w, &[x, y, u, v]) in out.iter_mut().zip(pairs) {
        let err = (a * x + b * y + tx - u).hypot(c * x + d * y + ty - v);
        *w = if err <= tau { 1.0 } else { tau / err };
    }
}

fn accum_means_scalar(
    pairs: &[Pair],
    w_at: impl Fn(usize) -> f64,
    (mut sw, mut sx, mut sy, mut su, mut sv): (f64, f64, f64, f64, f64),
) -> (f64, f64, f64, f64, f64) {
    for (i, &[x, y, u, v]) in pairs.iter().enumerate() {
        let w = w_at(i);
        (sw, sx, sy, su, sv) = (sw + w, sx + w * x, sy + w * y, su + w * u, sv + w * v);
    }
    (sw, sx, sy, su, sv)
}

fn accum_moments_scalar(
    pairs: &[Pair],
    w_at: impl Fn(usize) -> f64,
    (mx, my, mu, mv): (f64, f64, f64, f64),
    [
        mut sxx,
        mut sxy,
        mut syy,
        mut sxu,
        mut syu,
        mut sxv,
        mut syv,
    ]: [f64; 7],
) -> [f64; 7] {
    for (i, &[x, y, u, v]) in pairs.iter().enumerate() {
        let w = w_at(i);
        let (x, y, u, v) = (x - mx, y - my, u - mu, v - mv);
        (sxx, sxy, syy) = (sxx + w * x * x, sxy + w * x * y, syy + w * y * y);
        (sxu, syu, sxv, syv) = (
            sxu + w * x * u,
            syu + w * y * u,
            sxv + w * x * v,
            syv + w * y * v,
        );
    }
    [sxx, sxy, syy, sxu, syu, sxv, syv]
}

fn solve_wls(
    (mx, my, mu, mv): (f64, f64, f64, f64),
    [sxx, sxy, syy, sxu, syu, sxv, syv]: [f64; 7],
    rotzoom_only: bool,
) -> [Option<Model>; 2] {
    let model = |a, b, c, d| [a, b, c, d, mu - a * mx - b * my, mv - c * mx - d * my];
    let den = sxx + syy;
    let rotzoom = (den >= 1.0).then(|| {
        let (a, c) = ((sxu + syv) / den, (syu - sxv) / den);
        model(a, c, -c, a)
    });
    let det = sxx * syy - sxy * sxy;
    let affine = (!rotzoom_only && det.abs() >= 1.0).then(|| {
        let solve = |bx: f64, by: f64| ((bx * syy - by * sxy) / det, (by * sxx - bx * sxy) / det);
        let ((a, b), (c, d)) = (solve(sxu, syu), solve(sxv, syv));
        model(a, b, c, d)
    });
    [rotzoom, affine]
}

fn wls_scalar(pairs: &[Pair], weights: Option<&[f64]>, rotzoom_only: bool) -> [Option<Model>; 2] {
    let w_at = |i: usize| weights.and_then(|w| w.get(i).copied()).unwrap_or(1.0);
    let (sw, sx, sy, su, sv) = accum_means_scalar(pairs, w_at, (0.0, 0.0, 0.0, 0.0, 0.0));
    if sw <= 0.0 {
        return [None, None];
    }
    let means = (sx / sw, sy / sw, su / sw, sv / sw);
    let moments = accum_moments_scalar(pairs, w_at, means, [0.0; 7]);
    solve_wls(means, moments, rotzoom_only)
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn wls_soa<S: Simd>(
    simd: S,
    soa: &SoaPairs<'_>,
    weights: Option<(&[[f64; 4]], &[f64])>,
    rotzoom_only: bool,
) -> [Option<Model>; 2] {
    let zero = f64x4::splat(simd, 0.0);
    let one = f64x4::splat(simd, 1.0);
    let (mut vsw, mut vsx, mut vsy, mut vsu, mut vsv) = (zero, zero, zero, zero, zero);
    for (i, &[xs, ys, us, vs]) in soa.chunks.iter().enumerate() {
        let w = weights.map_or(one, |(wc, _)| f64x4::load_array_ref(simd, &wc[i]));
        vsw += w;
        vsx += w * f64x4::load_array_ref(simd, &xs);
        vsy += w * f64x4::load_array_ref(simd, &ys);
        vsu += w * f64x4::load_array_ref(simd, &us);
        vsv += w * f64x4::load_array_ref(simd, &vs);
    }
    let tail_w = |i: usize| weights.map_or(1.0, |(_, wt)| wt[i]);
    let (sw, sx, sy, su, sv) = accum_means_scalar(
        soa.tail,
        tail_w,
        (
            vsw.reduce_sum(),
            vsx.reduce_sum(),
            vsy.reduce_sum(),
            vsu.reduce_sum(),
            vsv.reduce_sum(),
        ),
    );
    if sw <= 0.0 {
        return [None, None];
    }
    let means = (sx / sw, sy / sw, su / sw, sv / sw);
    let (vmx, vmy, vmu, vmv) = (
        f64x4::splat(simd, means.0),
        f64x4::splat(simd, means.1),
        f64x4::splat(simd, means.2),
        f64x4::splat(simd, means.3),
    );
    let (mut vsxx, mut vsxy, mut vsyy, mut vsxu, mut vsyu, mut vsxv, mut vsyv) =
        (zero, zero, zero, zero, zero, zero, zero);
    for (i, &[xs, ys, us, vs]) in soa.chunks.iter().enumerate() {
        let w = weights.map_or(one, |(wc, _)| f64x4::load_array_ref(simd, &wc[i]));
        let x = f64x4::load_array_ref(simd, &xs) - vmx;
        let y = f64x4::load_array_ref(simd, &ys) - vmy;
        let u = f64x4::load_array_ref(simd, &us) - vmu;
        let v = f64x4::load_array_ref(simd, &vs) - vmv;
        let (wx, wy) = (w * x, w * y);
        vsxx += wx * x;
        vsxy += wx * y;
        vsyy += wy * y;
        vsxu += wx * u;
        vsyu += wy * u;
        vsxv += wx * v;
        vsyv += wy * v;
    }
    let moments = accum_moments_scalar(
        soa.tail,
        tail_w,
        means,
        [
            vsxx.reduce_sum(),
            vsxy.reduce_sum(),
            vsyy.reduce_sum(),
            vsxu.reduce_sum(),
            vsyu.reduce_sum(),
            vsxv.reduce_sum(),
            vsyv.reduce_sum(),
        ],
    );
    solve_wls(means, moments, rotzoom_only)
}

#[inline(never)]
fn wls_soa_simd(
    soa: &SoaPairs<'_>,
    weights: Option<(&[[f64; 4]], &[f64])>,
    rotzoom_only: bool,
) -> [Option<Model>; 2] {
    encode_simd!(simd => wls_soa(simd, soa, weights, rotzoom_only))
}

/// Weighted least-squares (`ROTZOOM` and `AFFINE`) with Huber IRLS passes.
#[inline(never)]
pub(super) fn irls_fit(pairs: &[Pair], rotzoom_only: bool, tau: f64) -> Option<[Option<Model>; 2]> {
    let idx = usize::from(!rotzoom_only);
    if pairs.len() < 8 {
        let mut models = wls_scalar(pairs, None, rotzoom_only);
        let mut model = models[idx].or(models[0])?;
        let mut weights = [1.0; 7];
        let weights = &mut weights[..pairs.len()];
        for _ in 0..2 {
            huber_weights_scalar(&model, pairs, tau, weights);
            models = wls_scalar(pairs, Some(weights), rotzoom_only);
            model = models[idx].or(models[0])?;
        }
        return Some(models);
    }
    let soa = SoaPairs::pack(pairs);
    let mut w_chunks = vec![[0.0f64; 4]; soa.chunks.len()];
    let mut w_tail = [0.0f64; 3];
    let mut models = [None, None];
    for iter in 0..3 {
        let w = (iter > 0).then_some((&w_chunks[..], &w_tail[..soa.tail.len()]));
        models = wls_soa_simd(&soa, w, rotzoom_only);
        let model = models[idx].or(models[0])?;
        if iter == 2 {
            break;
        }
        encode_simd!(simd => {
            let one = f64x4::splat(simd, 1.0);
            let vtau = f64x4::splat(simd, tau);
            let [va, vb, vc, vd, vtx, vty] = model.map(|v| f64x4::splat(simd, v));
            for (dst, &[xs, ys, us, vs]) in w_chunks.iter_mut().zip(&soa.chunks) {
                let x = f64x4::load_array_ref(simd, &xs);
                let y = f64x4::load_array_ref(simd, &ys);
                let eu = va * x + vb * y + vtx - f64x4::load_array_ref(simd, &us);
                let ev = vc * x + vd * y + vty - f64x4::load_array_ref(simd, &vs);
                let err = (eu * eu + ev * ev).sqrt();
                err.simd_le(vtau).select(one, vtau / err).store_array(dst);
            }
        });
        huber_weights_scalar(&model, soa.tail, tau, &mut w_tail[..soa.tail.len()]);
    }
    Some(models)
}

/// Weighted rotation-zoom (slot 0) and affine (slot 1) fits over `pairs`.
pub(super) fn weighted_least_squares(
    pairs: &[Pair],
    weights: Option<&[f64]>,
    rotzoom_only: bool,
) -> [Option<Model>; 2] {
    if pairs.len() < 8 || weights.is_some_and(|w| w.len() < pairs.len()) {
        return wls_scalar(pairs, weights, rotzoom_only);
    }
    let soa = SoaPairs::pack(pairs);
    let w_parts = weights.map(|w| w[..pairs.len()].as_chunks::<4>());
    wls_soa_simd(&soa, w_parts, rotzoom_only)
}

pub(super) fn linear_motion([a, b, c, d, ..]: Model, w: f64, h: f64) -> f64 {
    ((a - 1.0).abs() * w + b.abs() * h).max(c.abs() * w + (d - 1.0).abs() * h) / 2.0
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn count_inlier_misses<S: Simd>(
    simd: S,
    &[xs, ys, us, vs]: &[[f64; 4]; 4],
    [va, vb, vc, vd, vtx, vty]: [f64x4<S>; 6],
    r2: f64x4<S>,
) -> usize {
    let x = f64x4::load_array_ref(simd, &xs);
    let y = f64x4::load_array_ref(simd, &ys);
    let eu = va * x + vb * y + vtx - f64x4::load_array_ref(simd, &us);
    let ev = vc * x + vd * y + vty - f64x4::load_array_ref(simd, &vs);
    let miss = !(eu * eu + ev * ev).simd_le(r2);
    ((miss.to_bitmask() as u8) & 0xF).count_ones() as usize
}

/// Keeps the first highest-scoring hypothesis if it covers `required` pairs.
/// Counting misses in small groups bounds the extra work after a loss becomes certain.
#[inline(never)]
pub(super) fn select_inliers(
    mut pairs: Vec<Pair>,
    required: usize,
    iterations: usize,
    sample: &mut dyn FnMut(&[Pair]) -> [Option<Model>; 2],
    radius: f64,
) -> Option<Vec<Pair>> {
    if pairs.len() < MIN_PAIRS || required > pairs.len() {
        return None;
    }
    let r2_scalar = radius * radius;
    let fits = |&[a, b, c, d, tx, ty]: &Model, &[x, y, u, v]: &Pair| {
        let eu = a * x + b * y + tx - u;
        let ev = c * x + d * y + ty - v;
        eu * eu + ev * ev <= r2_scalar
    };
    let soa = SoaPairs::pack(&pairs);
    let (chunk_pairs, rem_chunk) = soa.chunks.as_chunks::<2>();
    let mut fewest_misses = pairs.len() - required + 1;
    let selected = encode_simd!(simd => {
        let r2 = f64x4::splat(simd, r2_scalar);
        let mut best = None;
        let mut all_fit = false;
        'hypothesis: for model in (0..iterations).flat_map(|_| sample(&pairs)).flatten() {
            if best.as_ref() == Some(&model) {
                continue;
            }
            let m = model.map(|v| f64x4::splat(simd, v));
            let mut misses = 0;
            for [c0, c1] in chunk_pairs {
                misses +=
                    count_inlier_misses(simd, c0, m, r2) + count_inlier_misses(simd, c1, m, r2);
                if misses >= fewest_misses {
                    continue 'hypothesis;
                }
            }
            if let [c] = rem_chunk {
                misses += count_inlier_misses(simd, c, m, r2);
            }
            misses += soa.tail.iter().filter(|pair| !fits(&model, pair)).count();
            if misses == 0 {
                all_fit = true;
                break;
            }
            if misses < fewest_misses {
                fewest_misses = misses;
                best = Some(model);
            }
        }
        if all_fit { Some(None) } else { best.map(Some) }
    });
    match selected? {
        None => Some(pairs),
        Some(model) => {
            pairs.retain(|pair| fits(&model, pair));
            Some(pairs)
        }
    }
}

/// A deterministic xorshift sampler of indices below its argument, seeded by
/// `seed`.
pub(crate) fn sampler(seed: u64) -> impl FnMut(usize) -> usize {
    let mut state = seed | 1;
    move |n| {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        (state.wrapping_mul(0x2545_F491_4F6C_DD1D) % n as u64) as usize
    }
}

/// The rotation-zoom through two pairs; `None` when they coincide.
fn two_point([x1, y1, u1, v1]: Pair, [x2, y2, u2, v2]: Pair) -> Option<Model> {
    let (dx, dy, du, dv) = (x2 - x1, y2 - y1, u2 - u1, v2 - v1);
    let norm = dx * dx + dy * dy;
    if norm < 1.0 {
        return None;
    }
    let a = (du * dx + dv * dy) / norm;
    let c = (du * dy - dv * dx) / norm;
    Some([a, c, -c, a, u1 - a * x1 - c * y1, v1 + c * x1 - a * y1])
}

/// A fitted model on the coded lattice, if its terms fit the coded ranges.
pub(super) fn quantize([m2, m3, m4, m5, tx, ty]: Model) -> Option<[i32; 6]> {
    let steps = |value: f64, step: i32, max: i32| {
        let steps = (value * PREC / f64::from(step)).round();
        (steps.abs() <= f64::from(max)).then_some(steps as i32 * step)
    };
    Some([
        steps(tx, TRANS_STEP, TRANS_MAX)?,
        steps(ty, TRANS_STEP, TRANS_MAX)?,
        (1 << 16) + steps(m2 - 1.0, ALPHA_STEP, ALPHA_MAX)?,
        steps(m3, ALPHA_STEP, ALPHA_MAX)?,
        steps(m4, ALPHA_STEP, ALPHA_MAX)?,
        (1 << 16) + steps(m5 - 1.0, ALPHA_STEP, ALPHA_MAX)?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equally_supported_models_keep_the_first_inlier_set_in_input_order() {
        let models = [4.0, -4.0].map(|shift| Some([1.0, 0.0, 0.0, 1.0, shift, 0.0]));
        for n in 16..=32 {
            let pairs: Vec<Pair> = (0..n)
                .map(|i| {
                    let x = f64::from((i * 13 % 32) * 16);
                    let shift = if i % 2 == 0 { 4.0 } else { -4.0 };
                    [x, 0.0, x + shift, INLIER_SAMPLES]
                })
                .collect();
            let expected = pairs.iter().copied().step_by(2).collect::<Vec<_>>();
            let selected = select_inliers(pairs, 1, 1, &mut |_| models, INLIER_SAMPLES);
            assert_eq!(selected, Some(expected));
        }
    }

    /// Pairs moved by a known zoom, rotation and shift, with a third of them
    /// outliers, give back that model on the coded lattice.
    #[test]
    fn ransac_recovers_a_rotation_zoom_among_outliers() {
        let (a, c, tx, ty) = (1.0 - 1.0 / 64.0, 1.0 / 128.0, 3.25, -1.5);
        let mut pairs = Vec::new();
        for row in 0..12 {
            for col in 0..16 {
                let (x, y) = (f64::from(col) * 16.0 + 8.0, f64::from(row) * 16.0 + 8.0);
                let (u, v) = (a * x + c * y + tx, -c * x + a * y + ty);
                let outlier = (row * 16 + col) % 3 == 0;
                let shift = if outlier { 9.0 + f64::from(col) } else { 0.0 };
                pairs.push([x, y, (u + shift).round(), (v - shift).round()]);
            }
        }
        let params = fit(&pairs, (256.0, 192.0), 7).unwrap().model.unwrap();
        let step = |value: f64| (value * PREC / 64.0).round() as i32 * 64;
        assert!(
            (params[2] - (1 << 16) - step(a - 1.0)).abs() <= 64,
            "{params:?}"
        );
        assert!((params[3] - step(c)).abs() <= 64, "{params:?}");
        assert!(
            (params[0] - (tx * PREC) as i32).abs() <= 3 * 8192,
            "{params:?}"
        );
        assert_eq!((params[4], params[5]), (-params[3], params[2]));
        assert_eq!(params[0] % TRANS_STEP, 0);
    }

    /// Too few pairs, scattered vectors, the identity and a pure pan give no
    /// model.
    #[test]
    fn ransac_refuses_noise_and_the_identity() {
        let still: Vec<Pair> = (0..40)
            .map(|i| [f64::from(i) * 8.0, 4.0, f64::from(i) * 8.0, 4.0])
            .collect();
        assert_eq!(fit(&still[..8], (320.0, 8.0), 1), None);
        assert_eq!(fit(&still, (320.0, 8.0), 1), None);
        let noise: Vec<Pair> = (0..40)
            .map(|i| {
                let x = f64::from(i) * 8.0;
                [
                    x,
                    4.0,
                    x + f64::from((i * 37) % 23) - 11.0,
                    4.0 + f64::from((i * 11) % 19) - 9.0,
                ]
            })
            .collect();
        assert_eq!(fit(&noise, (320.0, 8.0), 1), None);
        let pan: Vec<Pair> = (0..40)
            .map(|i| [f64::from(i) * 8.0, 4.0, f64::from(i) * 8.0 + 3.0, 2.0])
            .collect();
        assert_eq!(
            fit(&pan, (320.0, 8.0), 1),
            None,
            "a pan is a translational vector"
        );
    }

    /// Full-sample vectors of still, panning, turning and zooming content: a pan
    /// with a near lower half and a slight turn have a model but do not turn, and
    /// a turn shows without a model when scattered vectors leave it less than
    /// half of the pairs.
    #[test]
    fn turns_and_zooms_differ_from_pans() {
        let still = [1.0, 0.0, 0.0, 0.0];
        let pan = [1.0, 0.0, 9.0, -4.0];
        let turn = [1.0, 1.0 / 64.0, -2.25, 2.75];
        let zoom = [1.0 - 1.0 / 64.0, 0.0, 2.75, 2.25];
        for (motion, near, scattered, model, turns) in [
            (still, 0.0, 0, false, false),
            (still, 0.0, 6, false, false),
            (pan, 0.0, 0, false, false),
            (pan, 0.0, 6, false, false),
            (pan, 3.0, 0, true, false),
            (turn, 0.0, 0, true, true),
            (turn, 0.0, 6, false, true),
            (zoom, 0.0, 0, true, true),
            (zoom, 0.0, 6, false, true),
            ([1.0, 1.0 / 140.0, 0.0, 0.0], 0.0, 0, true, false),
        ] {
            let [a, c, tx, ty] = motion;
            let pairs = (0..396).map(|i| {
                let (x, y) = (
                    f64::from(i % 22) * 16.0 + 8.0,
                    f64::from(i / 22) * 16.0 + 8.0,
                );
                let far = f64::from(u8::from(i * 7 % 10 < scattered)) * 4.0;
                let (dx, dy) = (f64::from(i * 37 % 23) + 2.0, f64::from(i * 11 % 19) + 2.0);
                let near = f64::from(u8::from(i >= 198)) * near;
                let (u, v) = (a * x + c * y + tx + near, a * y - c * x + ty);
                [x, y, (u + far * dx).round(), (v - far * dy).round()]
            });
            let found = fit(&pairs.collect::<Vec<_>>(), (352.0, 288.0), 3);
            let shown = found.map_or((false, false), |pair| (pair.model.is_some(), pair.turns));
            assert_eq!(
                shown,
                (model, turns),
                "{motion:?} {near} {scattered}: {found:?}"
            );
        }
    }

    fn select_inliers_scalar(
        mut pairs: Vec<Pair>,
        required: usize,
        iterations: usize,
        mut sample: impl FnMut(&[Pair]) -> [Option<Model>; 2],
        radius: f64,
    ) -> Option<Vec<Pair>> {
        if pairs.len() < MIN_PAIRS || required > pairs.len() {
            return None;
        }
        let fits = |&[a, b, c, d, tx, ty]: &Model, &[x, y, u, v]: &Pair| {
            let eu = a * x + b * y + tx - u;
            let ev = c * x + d * y + ty - v;
            eu * eu + ev * ev <= radius * radius
        };
        let mut best = None;
        let mut fewest_misses = pairs.len() - required + 1;
        let (groups, tail) = pairs.as_chunks::<8>();
        'hypothesis: for model in (0..iterations).flat_map(|_| sample(&pairs)).flatten() {
            if best.as_ref() == Some(&model) {
                continue;
            }
            let mut misses = 0;
            for chunk in groups {
                misses += chunk.iter().filter(|pair| !fits(&model, pair)).count();
                if misses >= fewest_misses {
                    continue 'hypothesis;
                }
            }
            misses += tail.iter().filter(|pair| !fits(&model, pair)).count();
            if misses == 0 {
                return Some(pairs);
            }
            if misses < fewest_misses {
                fewest_misses = misses;
                best = Some(model);
            }
        }
        let model = best?;
        pairs.retain(|pair| fits(&model, pair));
        Some(pairs)
    }

    fn irls_fit_scalar(pairs: &[Pair], rotzoom_only: bool, tau: f64) -> Option<[Option<Model>; 2]> {
        let mut models = wls_scalar(pairs, None, rotzoom_only);
        let idx = usize::from(!rotzoom_only);
        let mut model = models[idx].or(models[0])?;
        let mut weights = vec![1.0; pairs.len()];
        for _ in 0..2 {
            huber_weights_scalar(&model, pairs, tau, &mut weights);
            models = wls_scalar(pairs, Some(&weights), rotzoom_only);
            model = models[idx].or(models[0])?;
        }
        Some(models)
    }

    fn assert_models_close(got: [Option<Model>; 2], exp: [Option<Model>; 2], ctx: &str) {
        for slot in 0..2 {
            match (got[slot], exp[slot]) {
                (Some(a), Some(b)) => {
                    for k in 0..6 {
                        assert!(
                            (a[k] - b[k]).abs() <= 1e-10 * b[k].abs().max(1.0),
                            "{ctx} slot={slot} k={k}: {a:?} vs {b:?}"
                        );
                    }
                }
                (None, None) => {}
                _ => panic!("{ctx} slot={slot}: {got:?} vs {exp:?}"),
            }
        }
    }

    #[test]
    fn select_inliers_matches_scalar_bit_exact() {
        let radius = 1.5;
        let true_m = [
            1.0 + 1.0 / 512.0,
            1.0 / 1024.0,
            -1.0 / 768.0,
            1.0 - 1.0 / 512.0,
            2.25,
            -1.75,
        ];
        let alt_m = [1.0, 0.0, 0.0, 1.0, 2.25, -1.75];
        let hyps = [Some(alt_m), Some(true_m)];
        for n in 0..=35 {
            let pairs: Vec<Pair> = (0..n)
                .map(|i| {
                    let x = ((i * 197) % 3840) as f64;
                    let y = ((i * 113) % 2160) as f64;
                    let u0 = true_m[0] * x + true_m[1] * y + true_m[4];
                    let v0 = true_m[2] * x + true_m[3] * y + true_m[5];
                    let (du, dv) = match i % 5 {
                        0 => (radius, 0.0),
                        1 => (0.0, -radius),
                        2 => (radius + 1e-12, 0.0),
                        3 => (0.5, -0.5),
                        _ => (12.0, -9.0),
                    };
                    [x, y, u0 + du, v0 + dv]
                })
                .collect();
            for req in [1, (n / 2).max(1), n] {
                let got = select_inliers(pairs.clone(), req, 4, &mut |_| hyps, radius);
                let exp = select_inliers_scalar(pairs.clone(), req, 4, |_| hyps, radius);
                assert_eq!(got, exp, "n={n} req={req}");
            }
            let exact_pairs: Vec<Pair> = (0..n)
                .map(|i| {
                    let x = ((i * 151) % 3840) as f64;
                    let y = ((i * 89) % 2160) as f64;
                    [
                        x,
                        y,
                        true_m[0] * x + true_m[1] * y + true_m[4],
                        true_m[2] * x + true_m[3] * y + true_m[5],
                    ]
                })
                .collect();
            assert_eq!(
                select_inliers(
                    exact_pairs.clone(),
                    1,
                    2,
                    &mut |_| [Some(true_m), None],
                    radius
                ),
                select_inliers_scalar(exact_pairs, 1, 2, |_| [Some(true_m), None], radius),
                "all-inlier n={n}"
            );
        }
    }

    #[test]
    fn irls_and_wls_match_scalar() {
        let model = [
            1.0 + 1.0 / 256.0,
            1.0 / 512.0,
            -1.0 / 384.0,
            1.0 - 1.0 / 320.0,
            -3.5,
            4.25,
        ];
        for &n in &[2usize, 3, 8, 17, 35] {
            let pairs: Vec<Pair> = (0..n)
                .map(|i| {
                    let x = (((i * 317) % 3800) + 20) as f64;
                    let y = (((i * 211) % 2120) + 20) as f64;
                    let outlier = if i % 4 == 3 {
                        15.0
                    } else {
                        0.25 * (i % 3) as f64
                    };
                    let u = model[0] * x + model[1] * y + model[4] + outlier;
                    let v = model[2] * x + model[3] * y + model[5] - outlier * 0.5;
                    [x, y, u, v]
                })
                .collect();
            let weights: Vec<f64> = (0..n).map(|i| 0.2 + ((i * 7) % 11) as f64 * 0.1).collect();
            for rotzoom_only in [true, false] {
                assert_models_close(
                    weighted_least_squares(&pairs, None, rotzoom_only),
                    wls_scalar(&pairs, None, rotzoom_only),
                    &format!("wls unweighted n={n} rz={rotzoom_only}"),
                );
                assert_models_close(
                    weighted_least_squares(&pairs, Some(&weights), rotzoom_only),
                    wls_scalar(&pairs, Some(&weights), rotzoom_only),
                    &format!("wls weighted n={n} rz={rotzoom_only}"),
                );
                assert_models_close(
                    weighted_least_squares(&pairs, Some(&weights[..n / 2]), rotzoom_only),
                    wls_scalar(&pairs, Some(&weights[..n / 2]), rotzoom_only),
                    &format!("wls short-weights n={n} rz={rotzoom_only}"),
                );
                let got_irls = irls_fit(&pairs, rotzoom_only, INLIER_SAMPLES);
                let exp_irls = irls_fit_scalar(&pairs, rotzoom_only, INLIER_SAMPLES);
                match (got_irls, exp_irls) {
                    (Some(a), Some(b)) => {
                        assert_models_close(a, b, &format!("irls n={n} rz={rotzoom_only}"));
                    }
                    (None, None) => {}
                    _ => panic!("irls n={n} rz={rotzoom_only}: {got_irls:?} vs {exp_irls:?}"),
                }
            }
        }
    }
}
