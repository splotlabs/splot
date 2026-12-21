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
use splot_recon::{
    BitDepth, InterpolationFilter, PlaneSlice, SubpelPredictParams, WarpPredictBlockParams,
    WarpShear, subpel_predict_block_into_with, warp_predict_block_into_with,
};

use crate::global_motion::{
    ALPHA_MAX, ALPHA_STEP, MIN_CORNER_SAMPLES, MIN_INLIER_PERCENT, MIN_PAIRS, MIN_TEXTURE, PREC,
    Pair, TRANS_MAX, TRANS_STEP, sampler, select_inliers,
};
use crate::kernels::{BlockDims, kernels};
use crate::lookahead::BlockMotion;

/// RANSAC hypotheses per pair of frames.
const ITERATIONS: usize = 128;
/// The distance, in full-resolution luma samples, within which a pair fits.
const INLIER_SAMPLES: f64 = 1.0;
/// `Default_Warp_Params`.
const IDENTITY: [i32; 6] = [0, 0, 1 << 16, 0, 0, 1 << 16];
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

/// The luma of the current and the reference source frames.
pub(crate) struct LumaPair<'a> {
    pub(crate) current: &'a [u16],
    pub(crate) reference: &'a [u16],
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) bit_depth: BitDepth,
}

/// An affine `[m2, m3, m4, m5, tx, ty]`: `u = m2 x + m3 y + tx`,
/// `v = m4 x + m5 y + ty`.
type Model = [f64; 6];

/// The kept `gm_params` of `frames`, from the lookahead vectors `motion` of
/// the textured blocks of side `block` (`(cols, rows)` of them, `intra` their
/// intra SATDs); `sad_per_bit` (Q8) weighs the parameter bits; `seed` makes
/// the sampling deterministic.
pub(crate) fn estimate(
    frames: &LumaPair<'_>,
    (motion, intra): (&[BlockMotion], &[u32]),
    ((cols, rows), block): ((usize, usize), usize),
    sad_per_bit: u64,
    seed: u64,
) -> Option<[i32; 6]> {
    let scale = (block / crate::lookahead::BLOCK) as i32;
    let mut pairs = Vec::new();
    let mut predicted = vec![0u16; block * block];
    let mut seen = Vec::new();
    for row in 0..rows {
        for col in 0..cols {
            let index = row * cols + col;
            let (Some(found), Some(&cost)) = (motion.get(index), intra.get(index)) else {
                continue;
            };
            if cost < MIN_TEXTURE || found.cost >= cost {
                continue;
            }
            let (x, y) = (col * block, row * block);
            let start = (found.mv.0 * scale * 8, found.mv.1 * scale * 8);
            if let Some((dx, dy)) = refine_vector(
                frames,
                (x, y, block),
                start,
                scale * 8,
                &mut predicted,
                &mut seen,
            ) {
                let (cx, cy) = (x as f64 + block as f64 / 2.0, y as f64 + block as f64 / 2.0);
                pairs.push([cx, cy, cx + f64::from(dx) / 8.0, cy + f64::from(dy) / 8.0]);
            }
        }
    }
    let inliers = ransac(pairs, seed)?;
    let rotzoom_ls = least_squares(&inliers, true);
    let affine_ls = least_squares(&inliers, false);
    let model_corner = |[m2, m3, m4, m5, _, _]: &Model| {
        let (w, h) = (frames.width as f64, frames.height as f64);
        ((m2 - 1.0).abs() * w + m3.abs() * h).max(m4.abs() * w + (m5 - 1.0).abs() * h) / 2.0
    };
    let max_ls_corner = rotzoom_ls
        .as_ref()
        .map_or(0.0, model_corner)
        .max(affine_ls.as_ref().map_or(0.0, model_corner));
    if max_ls_corner < MIN_CORNER_SAMPLES * 0.5 {
        return None;
    }
    let bits = |params: &[i32; 6]| param_bits(params).map(|b| b * sad_per_bit / 256);
    let zero = warp_sad(frames, &IDENTITY)?;
    let n = inliers.len() as f64;
    let shift = [2, 3].map(|k| inliers.iter().map(|p| p[k] - p[k - 2]).sum::<f64>() / n);
    let trans_start = quantize([1.0, 0.0, 0.0, 1.0, shift[0], shift[1]], true)
        .and_then(|params| Some((warp_sad(frames, &params)?, params)))
        .filter(|&(sad, _)| sad < zero)
        .unwrap_or((zero, IDENTITY));
    let (translation, _) = descend_from(trans_start, &[0, 1], true, |params| {
        warp_sad(frames, params)
    });
    let baseline = zero.min(translation);
    let mut best: Option<(u64, [i32; 6])> = None;
    for (rotzoom, model_ls) in [(true, rotzoom_ls), (false, affine_ls)] {
        let Some(start) = model_ls.and_then(|m| quantize(m, rotzoom)) else {
            continue;
        };
        let cost = |params: &[i32; 6]| Some(warp_sad(frames, params)? + bits(params)?);
        let terms: &[usize] = if rotzoom {
            &[2, 3, 0, 1]
        } else {
            &[2, 3, 4, 5, 0, 1]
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
    best.map(|(_, params)| params)
}

/// The vector of the block `(x, y, side)` in 1/8 samples from `start`: a
/// diamond descent on the source luma by `range`, then by halves down to a
/// quarter sample; `None` for a block outside the frame.
fn refine_vector(
    frames: &LumaPair<'_>,
    (x, y, side): (usize, usize, usize),
    start: (i32, i32),
    range: i32,
    predicted: &mut [u16],
    seen: &mut Vec<(i32, i32)>,
) -> Option<(i32, i32)> {
    if x + side > frames.width || y + side > frames.height {
        return None;
    }
    seen.clear();
    seen.push(start);
    let mut best = (block_sad(frames, (x, y, side), start, predicted)?, start);
    let mut step = range.max(8);
    while step >= 2 {
        let mut moved = true;
        while moved {
            moved = false;
            let (_, (mx, my)) = best;
            for (dx, dy) in [
                (-1, 0),
                (1, 0),
                (0, -1),
                (0, 1),
                (-1, -1),
                (1, 1),
                (-1, 1),
                (1, -1),
            ] {
                let mv = (mx + dx * step, my + dy * step);
                if (mv.0 - start.0).abs() > range + 8
                    || (mv.1 - start.1).abs() > range + 8
                    || seen.contains(&mv)
                {
                    continue;
                }
                seen.push(mv);
                if let Some(sad) = block_sad(frames, (x, y, side), mv, predicted)
                    && sad < best.0
                {
                    (best, moved) = ((sad, mv), true);
                }
            }
        }
        step /= 2;
    }
    Some(best.1)
}

/// The luma SAD of the block `(x, y, side)` against its 8-tap prediction
/// from the reference at `mv` (1/8 samples).
fn block_sad(
    frames: &LumaPair<'_>,
    (x, y, side): (usize, usize, usize),
    (mx, my): (i32, i32),
    predicted: &mut [u16],
) -> Option<u64> {
    let dims = BlockDims::new(side, side).ok()?;
    let src = frames.current.get(y * frames.width + x..)?;
    if mx.trailing_zeros() >= 3 && my.trailing_zeros() >= 3 {
        let rx = isize::try_from(x).ok()? + isize::try_from(mx >> 3).ok()?;
        let ry = isize::try_from(y).ok()? + isize::try_from(my >> 3).ok()?;
        if rx >= 0
            && ry >= 0
            && (rx as usize) + side <= frames.width
            && (ry as usize) + side <= frames.height
        {
            let reference = frames
                .reference
                .get(ry as usize * frames.width + rx as usize..)?;
            return Some(u64::from(kernels().sad(
                src,
                frames.width,
                reference,
                frames.width,
                dims,
            )));
        }
    }
    let view = PlaneSlice::from_contiguous(frames.reference, frames.width, frames.height).ok()?;
    let params = SubpelPredictParams {
        interp: InterpolationFilter::EightTap,
        w: side,
        h: side,
        start_x: ((x as i32) * 8 + mx) << 7,
        start_y: ((y as i32) * 8 + my) << 7,
        step_x: 1 << 10,
        step_y: 1 << 10,
        first_x: 0,
        first_y: 0,
        last_x: frames.width as i32 - 1,
        last_y: frames.height as i32 - 1,
        bit_depth: frames.bit_depth,
    };
    subpel_predict_block_into_with(crate::simd_backend()?, &view, &params, predicted).ok()?;
    Some(u64::from(kernels().sad(
        src,
        frames.width,
        predicted,
        side,
        dims,
    )))
}

/// The luma SAD of the decoder's block warp with `params` over the cost grid;
/// `None` for a model whose shear the decoder refuses.
fn warp_sad(frames: &LumaPair<'_>, params: &[i32; 6]) -> Option<u64> {
    if *params == IDENTITY {
        let dims = BlockDims::new(8, 8).ok()?;
        let mut sad = 0u64;
        for y in (0..frames.height.saturating_sub(7)).step_by(COST_GRID) {
            let row_off = y * frames.width;
            for x in (0..frames.width.saturating_sub(7)).step_by(COST_GRID) {
                let off = row_off + x;
                sad += u64::from(kernels().sad(
                    &frames.current[off..],
                    frames.width,
                    &frames.reference[off..],
                    frames.width,
                    dims,
                ));
            }
        }
        return Some(sad);
    }
    WarpShear::new(*params)?;
    let backend = crate::simd_backend()?;
    let view = PlaneSlice::from_contiguous(frames.reference, frames.width, frames.height).ok()?;
    let max = i32::from(frames.bit_depth.max_sample());
    let mut predicted = [0; 64];
    let mut sad = 0;
    for y in (0..frames.height.saturating_sub(7)).step_by(COST_GRID) {
        for x in (0..frames.width.saturating_sub(7)).step_by(COST_GRID) {
            let block = WarpPredictBlockParams {
                warp_params: *params,
                block_x: x as i32,
                block_y: y as i32,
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
            warp_predict_block_into_with(backend, &view, &block, false, &mut predicted).ok()?;
            let mut clamped = [0u16; 64];
            for (dst, &b) in clamped.iter_mut().zip(&predicted) {
                *dst = b.clamp(0, max) as u16;
            }
            let dims = BlockDims::new(8, 8).ok()?;
            sad += u64::from(kernels().sad(
                &frames.current[y * frames.width + x..],
                frames.width,
                &clamped,
                8,
                dims,
            ));
        }
    }
    Some(sad)
}

/// The inliers of the `ROTZOOM` or `AFFINE` hypothesis that most pairs fit;
/// `None` when fewer than [`MIN_PAIRS`] or [`MIN_INLIER_PERCENT`]% of `pairs`
/// agree.
fn ransac(pairs: Vec<Pair>, seed: u64) -> Option<Vec<Pair>> {
    let total = pairs.len();
    let mut next = sampler(seed);
    let fits = |model: &Model, &[x, y, u, v]: &Pair| {
        let (eu, ev) = (
            model[0] * x + model[1] * y + model[4] - u,
            model[2] * x + model[3] * y + model[5] - v,
        );
        eu * eu + ev * ev <= INLIER_SAMPLES * INLIER_SAMPLES
    };
    select_inliers(
        pairs,
        ITERATIONS,
        |pairs| {
            let picked =
                [next(pairs.len()), next(pairs.len()), next(pairs.len())].map(|i| pairs[i]);
            [
                least_squares(&picked[..2], true),
                least_squares(&picked, false),
            ]
        },
        fits,
    )
    .filter(|inliers| {
        inliers.len() >= MIN_PAIRS && inliers.len() * 100 >= total * MIN_INLIER_PERCENT
    })
}

/// The largest frame-corner displacement, in luma samples, produced by the
/// non-translational linear terms of `params` relative to a pure translation.
fn corner_motion(params: &[i32; 6], width: usize, height: usize) -> f64 {
    let (w, h) = (width as f64, height as f64);
    let da = f64::from(params[2] - (1 << 16)).abs() / PREC;
    let db = f64::from(params[3]).abs() / PREC;
    let dc = f64::from(params[4]).abs() / PREC;
    let dd = f64::from(params[5] - (1 << 16)).abs() / PREC;
    (da * w + db * h).max(dc * w + dd * h) / 2.0
}

/// The least-squares `ROTZOOM` (with `rotzoom`) or `AFFINE` model of
/// `pairs`; `None` for degenerate points.
fn least_squares(pairs: &[Pair], rotzoom: bool) -> Option<Model> {
    let n = pairs.len() as f64;
    let mean = |k: usize| pairs.iter().map(|pair| pair[k]).sum::<f64>() / n;
    let (mx, my, mu, mv) = (mean(0), mean(1), mean(2), mean(3));
    let centred = pairs
        .iter()
        .map(|&[x, y, u, v]| (x - mx, y - my, u - mu, v - mv));
    let (mut sxx, mut sxy, mut syy, mut sxu, mut syu, mut sxv, mut syv) =
        (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
    for (x, y, u, v) in centred {
        (sxx, sxy, syy) = (sxx + x * x, sxy + x * y, syy + y * y);
        (sxu, syu, sxv, syv) = (sxu + x * u, syu + y * u, sxv + x * v, syv + y * v);
    }
    let [m2, m3, m4, m5] = if rotzoom {
        let den = sxx + syy;
        if den < 1.0 {
            return None;
        }
        let (a, c) = ((sxu + syv) / den, (syu - sxv) / den);
        [a, c, -c, a]
    } else {
        let det = sxx * syy - sxy * sxy;
        if det.abs() < 1.0 {
            return None;
        }
        let solve = |bx: f64, by: f64| ((bx * syy - by * sxy) / det, (by * sxx - bx * sxy) / det);
        let ((m2, m3), (m4, m5)) = (solve(sxu, syu), solve(sxv, syv));
        [m2, m3, m4, m5]
    };
    Some([
        m2,
        m3,
        m4,
        m5,
        mu - m2 * mx - m3 * my,
        mv - m4 * mx - m5 * my,
    ])
}

/// `model` on the coded lattice as `gm_params`, `ROTZOOM` terms tied with
/// `rotzoom`; `None` past the coded ranges.
fn quantize([m2, m3, m4, m5, tx, ty]: Model, rotzoom: bool) -> Option<[i32; 6]> {
    let steps = |value: f64, step: i32, max: i32| {
        let steps = (value * PREC / f64::from(step)).round();
        (steps.abs() <= f64::from(max)).then_some(steps as i32 * step)
    };
    let (m4, m5) = if rotzoom { (-m3, m2) } else { (m4, m5) };
    Some([
        steps(tx, TRANS_STEP, TRANS_MAX)?,
        steps(ty, TRANS_STEP, TRANS_MAX)?,
        (1 << 16) + steps(m2 - 1.0, ALPHA_STEP, ALPHA_MAX)?,
        steps(m3, ALPHA_STEP, ALPHA_MAX)?,
        steps(m4, ALPHA_STEP, ALPHA_MAX)?,
        (1 << 16) + steps(m5 - 1.0, ALPHA_STEP, ALPHA_MAX)?,
    ])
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

/// The bits of `is_global`, `is_rot_zoom` and the coded terms of `params`
/// against `Default_Warp_Params` (§ 5.18.9.1, § 5.18.9.2).
fn param_bits(params: &[i32; 6]) -> Option<u64> {
    let rotzoom = params[4] == -params[3] && params[5] == params[2];
    let terms: &[usize] = if rotzoom {
        &[2, 3, 0, 1]
    } else {
        &[2, 3, 4, 5, 0, 1]
    };
    let mut writer = BitWriter::new();
    for &term in terms {
        write_global_param(&mut writer, term, IDENTITY[term], params[term]).ok()?;
    }
    Some(writer.bit_len() + 2)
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
                    mv: (
                        ((u - x) / 2.0).round() as i32,
                        ((v - y) / 2.0).round() as i32,
                    ),
                }
            })
            .collect()
    }

    fn run(params: [f64; 6]) -> Option<[i32; 6]> {
        let (width, height, cols, rows) = (256, 192, 16, 12);
        let (current, reference) = warped(width, height, params);
        let frames = LumaPair {
            current: &current,
            reference: &reference,
            width,
            height,
            bit_depth: BitDepth::Eight,
        };
        let motion = lookahead_vectors(params, (cols, rows));
        estimate(
            &frames,
            (&motion, &vec![1000; cols * rows]),
            ((cols, rows), 16),
            64,
            3,
        )
    }

    /// A zoom with a rotation and a shear gives back an `AFFINE` model within
    /// two coded steps of each term.
    #[test]
    fn the_estimator_recovers_an_affine_model() {
        let params = [
            1.0 + 1.0 / 64.0,
            1.0 / 128.0,
            -1.0 / 96.0,
            1.0 - 1.0 / 80.0,
            2.25,
            -1.5,
        ];
        let found = run(params).unwrap();
        let want = quantize(params, false).unwrap();
        for term in 2..6 {
            assert!(
                (found[term] - want[term]).abs() <= 2 * ALPHA_STEP,
                "{found:?} {want:?}"
            );
        }
        assert!(found[4] != -found[3], "{found:?} is no AFFINE model");
    }

    /// A pure translation codes no model: blocks code it as vectors.
    #[test]
    fn a_translation_codes_no_model() {
        assert_eq!(run([1.0, 0.0, 0.0, 1.0, 3.25, -2.5]), None);
    }

    /// A rotation-zoom background with a 35% static foreground occlusion still
    /// passes inlier and pixel-domain verification and recovers `ROTZOOM`.
    #[test]
    fn recovers_rotzoom_with_foreground_outliers() {
        let (w, h, cols, rows) = (256, 192, 16, 12);
        let params = [
            1.0 + 1.0 / 64.0,
            1.0 / 128.0,
            -1.0 / 128.0,
            1.0 + 1.0 / 64.0,
            -2.0,
            -1.5,
        ];
        let (mut current, reference) = warped(w, h, params);
        for y in 40..152 {
            for x in 64..192 {
                current[y * w + x] = reference[y * w + x];
            }
        }
        let frames = LumaPair {
            current: &current,
            reference: &reference,
            width: w,
            height: h,
            bit_depth: BitDepth::Eight,
        };
        let mut motion = lookahead_vectors(params, (cols, rows));
        for row in 3..9 {
            for col in 4..12 {
                motion[row * cols + col].mv = (0, 0);
            }
        }
        let found = estimate(
            &frames,
            (&motion, &vec![1000; cols * rows]),
            ((cols, rows), 16),
            3045,
            3,
        )
        .unwrap();
        assert!(corner_motion(&found, w, h) >= MIN_CORNER_SAMPLES);
        assert_eq!(
            (found[4], found[5]),
            (-found[3], found[2]),
            "{found:?} must keep ROTZOOM parameter ties"
        );
        let want = quantize(params, true).unwrap();
        for term in 2..6 {
            assert!(
                (found[term] - want[term]).abs() <= 4 * ALPHA_STEP,
                "{found:?} {want:?}"
            );
        }
    }

    /// Sub-pixel warps below `MIN_CORNER_SAMPLES`, low-inlier (< 50%) partial
    /// warps, and split-band panning parallax are rejected back to identity.
    #[test]
    fn rejects_subpixel_warps_low_inlier_coverage_and_parallax_pans() {
        assert_eq!(
            run([1.0 + 1.0 / 512.0, 0.0, 0.0, 1.0 + 1.0 / 512.0, 0.0, 0.0]),
            None,
            "sub-pixel corner motion must not emit a global model"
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
                let dx = ((row * 7 + col * 5) % 15) as i32 - 7;
                let dy = ((row * 3 + col * 11) % 13) as i32 - 6;
                motion[row * cols + col].mv = (dx, dy);
            }
        }
        let zoom_mv = lookahead_vectors(zoom, (cols, rows));
        motion[..cols * 4].copy_from_slice(&zoom_mv[..cols * 4]);
        let frames = LumaPair {
            current: &partial,
            reference: &reference,
            width: w,
            height: h,
            bit_depth: BitDepth::Eight,
        };
        assert_eq!(
            estimate(
                &frames,
                (&motion, &vec![1000; cols * rows]),
                ((cols, rows), 16),
                3045,
                5,
            ),
            None,
            "33% inlier zoom must be rejected"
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
                        let dy = f64::from((i * 13) % 27) - 13.0;
                        [x, y, x + dx, y + dy]
                    }
                })
                .collect()
        };
        assert_eq!(
            ransac(build_pairs(19), 5),
            None,
            "19/40 (47.5%) inliers must fail the 50% coverage gate"
        );
        assert_eq!(
            ransac(build_pairs(20), 5).map(|v| v.len()),
            Some(20),
            "20/40 (50%) inliers must pass the 50% coverage gate"
        );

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
        let parallax_frames = LumaPair {
            current: &parallax,
            reference: &reference,
            width: w,
            height: h,
            bit_depth: BitDepth::Eight,
        };
        assert_eq!(
            estimate(
                &parallax_frames,
                (&pan_mv, &vec![1000; cols * rows]),
                ((cols, rows), 16),
                3045,
                9,
            ),
            None,
            "pan with foreground parallax must not beat descended translation by margin"
        );
    }
}
