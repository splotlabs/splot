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
    BitDepth, InterpolationFilter, PlaneSlice, PreparedWarpPrediction, ReconSample,
    SubpelPredictParams, WarpPredictBlockParams, subpel_predict_block_strided_into_with,
};

use crate::frame::{SourceFrame, SourcePlanes};
use crate::global_motion::{
    ALPHA_MAX, ALPHA_STEP, IDENTITY, MIN_CORNER_SAMPLES, MIN_INLIER_PERCENT, MIN_PAIRS,
    MIN_TEXTURE, Model, PREC, Pair, TRANS_MAX, TRANS_STEP, centroid, linear_motion, quantize,
    sampler, select_inliers,
};
use crate::kernels::{BlockDims, sad_with};
use crate::lookahead::BlockMotion;
use splot_core::simd::SimdBackend;

/// RANSAC hypotheses per pair of frames.
const ITERATIONS: usize = 128;
/// The distance, in full-resolution luma samples, within which a pair fits.
const INLIER_SAMPLES: f64 = 1.0;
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
}

/// The kept `gm_params` of the frames `(current, reference)` of one sequence,
/// from the lookahead vectors of the textured blocks of the `grid`
/// `((columns, rows), side)` and their intra SATDs in `blocks`; `sad_per_bit`
/// (Q8) weighs the parameter bits; `seed` makes the sampling deterministic.
pub(crate) fn estimate(
    backend: SimdBackend,
    (current, reference): (&SourceFrame, &SourceFrame),
    blocks: (&[BlockMotion], &[u32]),
    grid: ((usize, usize), usize),
    sad_per_bit: u64,
    seed: u64,
) -> Option<[i32; 6]> {
    match current.planes() {
        SourcePlanes::Eight([(luma, _), ..]) => {
            let frames = LumaPair::new(backend, luma, current, reference)?;
            estimate_pair(&frames, blocks, grid, sad_per_bit, seed)
        }
        SourcePlanes::Ten([(luma, _), ..]) => {
            let frames = LumaPair::new(backend, luma, current, reference)?;
            estimate_pair(&frames, blocks, grid, sad_per_bit, seed)
        }
    }
}

/// [`estimate`] for one sample type.
fn estimate_pair<T: ReconSample>(
    frames: &LumaPair<'_, T>,
    (motion, intra): (&[BlockMotion], &[u32]),
    ((cols, rows), block): ((usize, usize), usize),
    sad_per_bit: u64,
    seed: u64,
) -> Option<[i32; 6]> {
    let scale = (block / crate::lookahead::BLOCK) as i32;
    let mut pairs = Vec::new();
    let mut predicted = vec![T::default(); block * block];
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
    let [rotzoom_ls, affine_ls] = least_squares(&inliers);
    let max_ls_corner = [rotzoom_ls, affine_ls]
        .into_iter()
        .flatten()
        .map(|m| linear_motion(m, frames.width as f64, frames.height as f64))
        .fold(0.0, f64::max);
    if max_ls_corner < MIN_CORNER_SAMPLES * 0.5 {
        return None;
    }
    let bits = |params: &[i32; 6]| param_bits(params).map(|b| b * sad_per_bit / 256);
    let zero = warp_sad(frames, &IDENTITY)?;
    let n = inliers.len() as f64;
    let shift = [2, 3].map(|k| inliers.iter().map(|p| p[k] - p[k - 2]).sum::<f64>() / n);
    let trans_start = quantize([1.0, 0.0, 0.0, 1.0, shift[0], shift[1]])
        .and_then(|params| Some((warp_sad(frames, &params)?, params)))
        .filter(|&(sad, _)| sad < zero)
        .unwrap_or((zero, IDENTITY));
    let (translation, _) = descend_from(trans_start, &[0, 1], true, |params| {
        warp_sad(frames, params)
    });
    let baseline = zero.min(translation);
    let mut best: Option<(u64, [i32; 6])> = None;
    for (rotzoom, model_ls) in [(true, rotzoom_ls), (false, affine_ls)] {
        let Some(start) = model_ls.and_then(quantize) else {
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
fn refine_vector<T: ReconSample>(
    frames: &LumaPair<'_, T>,
    (x, y, side): (usize, usize, usize),
    start: (i32, i32),
    range: i32,
    predicted: &mut [T],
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
fn block_sad<T: ReconSample>(
    frames: &LumaPair<'_, T>,
    (x, y, side): (usize, usize, usize),
    (mx, my): (i32, i32),
    predicted: &mut [T],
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
            return Some(u64::from(sad_with(
                Some(frames.backend),
                (src, frames.width),
                (reference, frames.width),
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
    subpel_predict_block_strided_into_with(frames.backend, &view, &params, predicted, side).ok()?;
    Some(u64::from(sad_with(
        Some(frames.backend),
        (src, frames.width),
        (predicted, side),
        dims,
    )))
}

/// The luma SAD of the decoder's block warp with `params` over the cost grid;
/// `None` for a model whose shear the decoder refuses.
fn warp_sad<T: ReconSample>(frames: &LumaPair<'_, T>, params: &[i32; 6]) -> Option<u64> {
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
    let warp = PreparedWarpPrediction::new(&block).ok()?;
    let mut predicted = [T::default(); 64];
    let mut sad = 0;
    for y in (0..frames.height.saturating_sub(7)).step_by(COST_GRID) {
        for x in (0..frames.width.saturating_sub(7)).step_by(COST_GRID) {
            warp.predict_clipped_into_with(frames.backend, &view, [x, y, 8, 8], &mut predicted, 8)
                .ok()?;
            sad += u64::from(sad_with(
                Some(frames.backend),
                (&frames.current[y * frames.width + x..], frames.width),
                (&predicted, 8),
                BlockDims::SQUARE_8,
            ));
        }
    }
    Some(sad)
}

/// The inliers of the `ROTZOOM` or `AFFINE` hypothesis that most pairs fit;
/// `None` when fewer than [`MIN_PAIRS`] or [`MIN_INLIER_PERCENT`]% of `pairs`
/// agree.
fn ransac(pairs: Vec<Pair>, seed: u64) -> Option<Vec<Pair>> {
    let mut next = sampler(seed);
    let required = (pairs.len() * MIN_INLIER_PERCENT)
        .div_ceil(100)
        .max(MIN_PAIRS);
    select_inliers(
        pairs,
        required,
        ITERATIONS,
        |pairs| {
            let picked =
                [next(pairs.len()), next(pairs.len()), next(pairs.len())].map(|i| pairs[i]);
            [least_squares(&picked[..2])[0], least_squares(&picked)[1]]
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

/// The rotation-zoom and affine fits share the same centred moments.
#[inline]
fn least_squares(pairs: &[Pair]) -> [Option<Model>; 2] {
    let [mx, my, mu, mv] = centroid(pairs);
    let centred = pairs
        .iter()
        .map(|&[x, y, u, v]| (x - mx, y - my, u - mu, v - mv));
    let (mut sxx, mut sxy, mut syy, mut sxu, mut syu, mut sxv, mut syv) =
        (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
    for (x, y, u, v) in centred {
        (sxx, sxy, syy) = (sxx + x * x, sxy + x * y, syy + y * y);
        (sxu, syu, sxv, syv) = (sxu + x * u, syu + y * u, sxv + x * v, syv + y * v);
    }
    let model = |a, b, c, d| [a, b, c, d, mu - a * mx - b * my, mv - c * mx - d * my];
    let den = sxx + syy;
    let det = sxx * syy - sxy * sxy;
    let rotzoom = (den >= 1.0).then(|| {
        let (a, c) = ((sxu + syv) / den, (syu - sxv) / den);
        model(a, c, -c, a)
    });
    let affine = (det.abs() >= 1.0).then(|| {
        let solve = |bx: f64, by: f64| ((bx * syy - by * sxy) / det, (by * sxx - bx * sxy) / det);
        let ((a, b), (c, d)) = (solve(sxu, syu), solve(sxv, syv));
        model(a, b, c, d)
    });
    [rotzoom, affine]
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
            (sad_per_bit, seed): (u64, u64),
        ) -> Option<[i32; 6]> {
            let frames = LumaPair {
                backend: crate::test_simd_backend(),
                current,
                reference,
                width: 256,
                height: 192,
                bit_depth: BitDepth::Eight,
            };
            let blocks = (motion, &[1000; 16 * 12][..]);
            estimate_pair(&frames, blocks, ((16, 12), 16), sad_per_bit, seed)
        }
        let search = (sad_per_bit, seed);
        let wide = model(current, reference, motion, search);
        let [current, reference] =
            [current, reference].map(|plane| plane.iter().map(|&v| v as u8).collect::<Vec<_>>());
        assert_eq!(model(&current, &reference, motion, search), wide);
        wide
    }

    #[test]
    fn warp_cost_reads_complete_cells_at_frame_stride() {
        for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
            let peak = bit_depth.max_sample();
            let current: Vec<_> = (0..25 * 24).map(|p| (p * 13) & peak).collect();
            let reference = [peak; 25 * 24];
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
                .map(|(_, &v)| u64::from(peak - v))
                .sum();
            assert_eq!(warp_sad(&frames, &IDENTITY), Some(sad));
            assert_eq!(
                warp_sad(&frames, &[8192, -24576, 66560, -512, 512, 66560]),
                Some(sad)
            );
            assert_eq!(warp_sad(&frames, &[0; 6]), None);
            if bit_depth == BitDepth::Eight {
                let current: Vec<u8> = current.iter().map(|&v| v as u8).collect();
                let frames = LumaPair {
                    backend: crate::test_simd_backend(),
                    current: &current,
                    reference: &[u8::MAX; 25 * 24],
                    width: 25,
                    height: 24,
                    bit_depth,
                };
                assert_eq!(warp_sad(&frames, &IDENTITY), Some(sad));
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
        let params = [
            1.0 + 1.0 / 64.0,
            1.0 / 128.0,
            -1.0 / 96.0,
            1.0 - 1.0 / 80.0,
            2.25,
            -1.5,
        ];
        let found = run(params).unwrap();
        let want = quantize(params).unwrap();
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
        let mut motion = lookahead_vectors(params, (cols, rows));
        for row in 3..9 {
            for col in 4..12 {
                motion[row * cols + col].mv = (0, 0);
            }
        }
        let found = run_grid(&current, &reference, &motion, 3045, 3).unwrap();
        assert!(corner_motion(&found, w, h) >= MIN_CORNER_SAMPLES);
        assert_eq!(
            (found[4], found[5]),
            (-found[3], found[2]),
            "{found:?} must keep ROTZOOM parameter ties"
        );
        let want = quantize(params).unwrap();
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
        assert_eq!(
            run_grid(&partial, &reference, &motion, 3045, 5),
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
        assert_eq!(
            run_grid(&parallax, &reference, &pan_mv, 3045, 9),
            None,
            "pan with foreground parallax must not beat descended translation by margin"
        );
    }
}
