// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Joint luma fits for the three CfL filters in § 7.13.5.

use super::motion::load8;
use crate::encoder_syntax::{CFL_FILTERS_420, CFL_FILTERS_422};
use crate::frame::{SourceFrame, SourcePlanes};
use fearless_simd::{Simd, i32x4, prelude::*, u16x8};
use splot_recon::{PlaneSize, ReconSample};

/// Residual energy for all three CfL filters over complete chroma blocks.
pub(crate) fn costs(backend: splot_core::simd::SimdBackend, frame: &SourceFrame) -> [u128; 3] {
    let &[luma, chroma, _] = frame.plane_sizes() else {
        return [0; 3];
    };
    let (width, height) = (chroma.width(), chroma.height());
    if width < 4 || height < 4 || width == luma.width() {
        return [0; 3];
    }
    if width < 8 || height < 8 || luma.width() < 16 {
        return match frame.planes() {
            SourcePlanes::Eight(planes) => small_costs(planes, luma, chroma),
            SourcePlanes::Ten(planes) => small_costs(planes, luma, chroma),
        };
    }
    match frame.planes() {
        SourcePlanes::Eight(planes) => plane_costs(backend, planes, luma, chroma),
        SourcePlanes::Ten(planes) => plane_costs(backend, planes, luma, chroma),
    }
}

fn small_costs<T: ReconSample>(
    planes: [(&[T], usize); 3],
    y_size: PlaneSize,
    c_size: PlaneSize,
) -> [u128; 3] {
    let [
        (luma, luma_stride),
        (u_plane, u_stride),
        (v_plane, v_stride),
    ] = planes;
    let (luma_width, luma_height) = (y_size.width(), y_size.height());
    let (width, height) = (c_size.width(), c_size.height());
    let vertical = luma_height != height;
    let mut costs = [0u128; 3];
    for (filter, cost) in costs.iter_mut().enumerate() {
        for top in (0..height / 4 * 4).step_by(4) {
            for left in (0..width / 4 * 4).step_by(4) {
                for (plane, stride) in [(u_plane, u_stride), (v_plane, v_stride)] {
                    let mut sums = [0i128; 5];
                    for row in top..top + 4 {
                        for col in left..left + 4 {
                            let l = i128::from(crate::cfl_filter::luma_at_strided(
                                luma,
                                luma_stride,
                                (luma_width, luma_height),
                                vertical,
                                filter,
                                col,
                                row,
                            ));
                            let c = i128::from(plane[row * stride + col].to_u16());
                            for (sum, term) in sums.iter_mut().zip([l, c, l * l, c * c, l * c]) {
                                *sum += term;
                            }
                        }
                    }
                    let [sl, sc, ll, cc, lc] = sums;
                    let den = 16 * ll - sl * sl;
                    let dot = 16 * lc - sl * sc;
                    let fit = if den > 0 { dot * dot / den } else { 0 };
                    *cost += u128::try_from(16 * cc - sc * sc - fit).unwrap_or(0);
                }
            }
        }
    }
    costs
}

fn hadamard_2d(buf: &mut [i32], tile: usize) {
    for row in buf.chunks_exact_mut(tile) {
        super::distortion::hadamard_1d(row, 1);
    }
    for col in 0..tile {
        super::distortion::hadamard_1d(&mut buf[col..], tile);
    }
}

/// Scores explicit CfL `alpha in -8..=8` (`index = alpha + 8`, so `8` is `0`)
/// for both chroma planes in a single non-generic Walsh-Hadamard pass over
/// `u_ac = U - dc_u`, `v_ac = V - dc_v`, and `luma_diff = L_q3 - average_q3`,
/// falling back to clipped pixel-domain SATD for any `(plane, alpha)` pair that
/// can saturate `[0, max_sample]`.
#[inline(never)]
pub(crate) fn alpha_satds(
    backend: Option<splot_core::simd::SimdBackend>,
    (u_ac, dc_u): (&[i16], i32),
    (v_ac, dc_v): (&[i16], i32),
    luma_diff: &[i16],
    (width, height): (usize, usize),
    max_sample: i32,
) -> ([u64; 17], [u64; 17]) {
    let mut satds_u = [0u64; 17];
    let mut satds_v = [0u64; 17];
    let (mut min_l, mut max_l) = (i32::MAX, i32::MIN);
    for &l in &luma_diff[..width * height] {
        let li = i32::from(l);
        min_l = min_l.min(li);
        max_l = max_l.max(li);
    }
    let tile = super::distortion::satd_tile(width, height) as usize;
    let block_len = tile * tile;
    let (mut hl, mut hu, mut hv, mut hd) = ([0i32; 64], [0i32; 64], [0i32; 64], [0i32; 64]);
    for top in (0..height).step_by(tile) {
        for left in (0..width).step_by(tile) {
            for r in 0..tile {
                let row = (top + r) * width + left;
                let dst = r * tile;
                for c in 0..tile {
                    let idx = row + c;
                    hl[dst + c] = i32::from(luma_diff[idx]);
                    hu[dst + c] = i32::from(u_ac[idx]);
                    hv[dst + c] = i32::from(v_ac[idx]);
                }
            }
            hadamard_2d(&mut hu[..block_len], tile);
            hadamard_2d(&mut hv[..block_len], tile);
            for k in 0..block_len {
                satds_u[8] += u64::from(hu[k].unsigned_abs());
                satds_v[8] += u64::from(hv[k].unsigned_abs());
            }
            for alpha in 1..=8i32 {
                for k in 0..block_len {
                    hd[k] = splot_recon::math::round2_signed_i32(alpha * 32 * hl[k], 11);
                }
                hadamard_2d(&mut hd[..block_len], tile);
                let (pos, neg) = (8 + alpha as usize, 8 - alpha as usize);
                for k in 0..block_len {
                    let (u_k, v_k, d_k) = (hu[k], hv[k], hd[k]);
                    satds_u[pos] += u64::from((u_k - d_k).unsigned_abs());
                    satds_u[neg] += u64::from((u_k + d_k).unsigned_abs());
                    satds_v[pos] += u64::from((v_k - d_k).unsigned_abs());
                    satds_v[neg] += u64::from((v_k + d_k).unsigned_abs());
                }
            }
        }
    }
    if let Ok(dims) = super::BlockDims::new(width, height) {
        let (mut src_buf, mut pred) = (Vec::new(), Vec::new());
        for (ac, dc, satds) in [(u_ac, dc_u, &mut satds_u), (v_ac, dc_v, &mut satds_v)] {
            let mut has_src = false;
            for (idx, score) in satds.iter_mut().enumerate() {
                let alpha = idx as i32 - 8;
                if alpha == 0 {
                    continue;
                }
                let lo = splot_recon::math::round2_signed_i32(alpha * 32 * min_l, 11);
                let hi = splot_recon::math::round2_signed_i32(alpha * 32 * max_l, 11);
                let (d_min, d_max) = if lo <= hi { (lo, hi) } else { (hi, lo) };
                if dc + d_min < 0 || dc + d_max > max_sample {
                    if !has_src {
                        src_buf.clear();
                        src_buf.extend(
                            ac[..width * height]
                                .iter()
                                .map(|&d| (dc + i32::from(d)).clamp(0, max_sample) as u16),
                        );
                        has_src = true;
                    }
                    pred.clear();
                    pred.extend(luma_diff[..width * height].iter().map(|&l| {
                        let d = splot_recon::math::round2_signed_i32(alpha * 32 * i32::from(l), 11);
                        (dc + d).clamp(0, max_sample) as u16
                    }));
                    *score = super::distortion::satd_with(
                        backend,
                        (&src_buf, width),
                        (&pred, width),
                        dims,
                    );
                }
            }
        }
    }
    (satds_u, satds_v)
}

/// Best non-zero `(satd, alpha)` per plane and `[zero_u, zero_v]` SATDs from
/// [`alpha_satds`].
pub(crate) fn best_alpha_pair(
    satds_u: &[u64; 17],
    satds_v: &[u64; 17],
) -> ((u64, i8), (u64, i8), [u64; 2]) {
    let mut best_u = (u64::MAX, 0i8);
    let mut best_v = (u64::MAX, 0i8);
    for alpha in -8..=8i8 {
        if alpha == 0 {
            continue;
        }
        let idx = (alpha + 8) as usize;
        best_u = best_u.min((satds_u[idx], alpha));
        best_v = best_v.min((satds_v[idx], alpha));
    }
    (best_u, best_v, [satds_u[8], satds_v[8]])
}

fn plane_costs<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    planes: [(&[T], usize); 3],
    luma: PlaneSize,
    chroma: PlaneSize,
) -> [u128; 3] {
    super::encode_simd!(Some(backend),simd => if luma.height() != chroma.height() {
        fit::<_, _, true>(simd, planes, luma, chroma)
    } else {
        fit::<_, _, false>(simd, planes, luma, chroma)
    })
}

/// A filtered 10-bit sample is at most 8184 in Q3. The eight values per lane
/// sum in u16 and all 64 squares sum in u32. Square the covariance in i128.
fn fit<S: Simd, T: ReconSample, const VERTICAL: bool>(
    simd: S,
    planes: [(&[T], usize); 3],
    y_size: PlaneSize,
    c_size: PlaneSize,
) -> [u128; 3] {
    splot_core::in_scope!(simd, {
        let [luma, u_plane, v_plane] = planes.map(|(samples, _)| samples);
        let (luma_width, luma_height) = (y_size.width(), y_size.height());
        let (width, height) = (c_size.width(), c_size.height());
        let mut costs = [0u128; 3];
        let zero = i32x4::splat(simd, 0);
        let empty = u16x8::splat(simd, 0);
        let add_dot = |acc: i32x4<S>, a: u16x8<S>, b: u16x8<S>| {
            super::distortion::add_products8(acc, a.cast_signed(), b.cast_signed())
        };
        for top in (0..height / 8 * 8).step_by(8) {
            for left in (0..width / 8 * 8).step_by(8) {
                let mut sums = [empty; 5];
                let mut squares = [zero; 5];
                let mut cross = [[zero; 2]; 3];
                let x = 2 * left;
                let load = |y: usize| {
                    splot_core::in_scope!(simd, {
                        let row = &luma[y * luma_width..(y + 1) * luma_width];
                        let edge = |x: usize| u16x8::splat(simd, row[x].to_u16());
                        let lo = load8(simd, &row[x..x + 8]);
                        let hi = if x + 16 <= luma_width {
                            load8(simd, &row[x + 8..x + 16])
                        } else {
                            simd.slide_u16x8::<1>(load8(simd, &row[x + 7..x + 15]), edge(x + 14))
                        };
                        let (mid, right) = lo.deinterleave(hi);
                        let prev = simd.slide_u16x8::<7>(edge(x.saturating_sub(1)), right);
                        [prev, mid, right]
                    })
                };
                let mut above = if VERTICAL {
                    load((2 * top).saturating_sub(1))
                } else {
                    [empty; 3]
                };
                for row in top..top + 8 {
                    let pos = row * width + left;
                    let [cb, cr] = [u_plane, v_plane].map(|s| load8(simd, &s[pos..pos + 8]));
                    let mid = load(row << VERTICAL as usize);
                    let below = if VERTICAL {
                        load((2 * row + 1).min(luma_height - 1))
                    } else {
                        [empty; 3]
                    };
                    let filter = |index: usize| {
                        splot_core::in_scope!(simd, {
                            let taps =
                                |[prev, centre, right]: [u16x8<S>; 3], [a, b, c]: [i32; 3]| {
                                    prev * (a as u16) + centre * (b as u16) + right * (c as u16)
                                };
                            if VERTICAL {
                                let [upper, centre, lower] = CFL_FILTERS_420[index];
                                taps(above, upper) + taps(mid, centre) + taps(below, lower)
                            } else {
                                taps(mid, CFL_FILTERS_422[index])
                            }
                        })
                    };
                    let [l0, l1, l2] = [0, 1, 2].map(filter);
                    above = below;
                    for (i, s) in [l0, l1, l2, cb, cr].into_iter().enumerate() {
                        sums[i] += s;
                        squares[i] = add_dot(squares[i], s, s);
                        if i < 3 {
                            cross[i][0] = add_dot(cross[i][0], s, cb);
                            cross[i][1] = add_dot(cross[i][1], s, cr);
                        }
                    }
                }
                let sums = sums.map(|sum| i128::from(sum.pairwise_widening_add().reduce_sum()));
                let var: [i128; 5] = std::array::from_fn(|i| {
                    64 * i128::from(squares[i].cast_unsigned().reduce_sum()) - sums[i] * sums[i]
                });
                for (i, cost) in costs.iter_mut().enumerate() {
                    for (j, product) in cross[i].into_iter().enumerate() {
                        let cov = 64 * i128::from(product.reduce_sum()) - sums[i] * sums[j + 3];
                        let explained = if var[i] > 0 { cov * cov / var[i] } else { 0 };
                        *cost += u128::try_from(var[j + 3] - explained).unwrap_or(0);
                    }
                }
            }
        }
        costs
    })
}

#[cfg(test)]
pub(crate) fn costs_scalar(
    _backend: splot_core::simd::SimdBackend,
    frame: &SourceFrame,
) -> [u128; 3] {
    let &[luma, chroma, _] = frame.plane_sizes() else {
        return [0; 3];
    };
    let (width, height) = (chroma.width(), chroma.height());
    if width < 4 || height < 4 || luma.width() == width {
        return [0; 3];
    }
    if width < 8 || height < 8 || luma.width() < 16 {
        return match frame.planes() {
            SourcePlanes::Eight(planes) => small_costs(planes, luma, chroma),
            SourcePlanes::Ten(planes) => small_costs(planes, luma, chroma),
        };
    }
    let [source, u_plane, v_plane] = &frame.samples();
    let mut costs = [0; 3];
    for (filter, cost) in costs.iter_mut().enumerate() {
        for top in (0..height / 8 * 8).step_by(8) {
            for left in (0..width / 8 * 8).step_by(8) {
                for plane in [u_plane, v_plane] {
                    let mut sums = [0i128; 5];
                    for row in top..top + 8 {
                        for col in left..left + 8 {
                            let l = i128::from(crate::cfl_filter::luma_at_strided(
                                source,
                                luma.width(),
                                (luma.width(), luma.height()),
                                luma.height() != height,
                                filter,
                                col,
                                row,
                            ));
                            let c = i128::from(plane[row * width + col]);
                            for (sum, term) in sums.iter_mut().zip([l, c, l * l, c * c, l * c]) {
                                *sum += term;
                            }
                        }
                    }
                    let [sl, sc, ll, cc, lc] = sums;
                    let den = 64 * ll - sl * sl;
                    let dot = 64 * lc - sl * sc;
                    let fit = if den > 0 { dot * dot / den } else { 0 };
                    *cost += (64 * cc - sc * sc - fit) as u128;
                }
            }
        }
    }
    costs
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BitDepth, PixelFormat, config::Config, kernels::test_samples};
    use proptest::prelude::*;

    fn check(size: (u32, u32), format: PixelFormat, depth: BitDepth, seed: u32, pattern: u32) {
        let mut cfg = Config::new(size.0, size.1);
        cfg.bit_depth = depth;
        cfg.chroma = format;
        let sizes = cfg.plane_sizes().unwrap();
        let data = core::array::from_fn(|i| {
            let n = sizes[i].width() * sizes[i].height();
            let max = depth.max_sample();
            match pattern {
                0 => vec![0; n],
                1 => vec![max; n],
                2 => (0..n).map(|p| [0, max][(p + i) & 1]).collect(),
                3 if i == 1 => vec![0; n],
                4 if i == 2 => vec![max; n],
                _ => test_samples(n, u32::from(depth.bits()), seed.wrapping_add(i as u32)),
            }
        });
        let frame = SourceFrame::new(&cfg, 0, data).unwrap();
        assert_eq!(
            costs(crate::test_simd_backend(), &frame),
            costs_scalar(crate::test_simd_backend(), &frame),
            "{size:?} {format:?} {depth:?} pattern {pattern}"
        );
        if pattern <= 1 {
            assert_eq!(
                crate::cfl_filter::cfl_ds_filter(crate::test_simd_backend(), &frame),
                0
            );
        }
    }

    proptest! {
        #[test]
        fn fits_match_at_partial_and_odd_sizes(
            w in 1u32..100,
            h in 1u32..65,
            seed in any::<u32>(),
            ten in any::<bool>(),
            vertical in any::<bool>(),
        ) {
            let depth = if ten { BitDepth::Ten } else { BitDepth::Eight };
            let format = if vertical { PixelFormat::Yuv420 } else { PixelFormat::Yuv422 };
            check((w, h), format, depth, seed, 5);
        }
    }

    #[test]
    fn fits_match_at_extremes_and_across_every_block_boundary() {
        for format in [PixelFormat::Yuv420, PixelFormat::Yuv422] {
            for depth in [BitDepth::Eight, BitDepth::Ten] {
                for w in 14..=33 {
                    for pattern in 0..=5 {
                        check((w, 31), format, depth, 0x53ab, pattern);
                    }
                }
            }
        }
    }

    #[test]
    fn hadamard_cfl_alpha_satds_match_pixel_satd_including_clipping() {
        for (bits, dc_u, dc_v, scale_u, scale_v) in
            [(8u32, 128i32, 128i32, 4, -6), (10u32, 512i32, 12i32, -3, 8)]
        {
            let max_sample = (1i32 << bits) - 1;
            for (w, h) in [(4usize, 4usize), (8, 8), (16, 8)] {
                let luma = test_samples(w * h, bits, 0x1234 ^ (w as u32));
                let avg: i32 = luma.iter().map(|&x| i32::from(x) * 8).sum::<i32>() / (w * h) as i32;
                let luma_diff: Vec<i16> = luma
                    .iter()
                    .map(|&x| (i32::from(x) * 8 - avg) as i16)
                    .collect();
                let make_plane = |dc: i32, alpha: i32| -> Vec<u16> {
                    luma_diff
                        .iter()
                        .map(|&l| {
                            let d =
                                splot_recon::math::round2_signed_i32(alpha * 32 * i32::from(l), 11);
                            (dc + d).clamp(0, max_sample) as u16
                        })
                        .collect()
                };
                let u = make_plane(dc_u, scale_u);
                let v = make_plane(dc_v, scale_v);
                let u_ac: Vec<i16> = u.iter().map(|&s| (i32::from(s) - dc_u) as i16).collect();
                let v_ac: Vec<i16> = v.iter().map(|&s| (i32::from(s) - dc_v) as i16).collect();
                let backend = Some(crate::test_simd_backend());
                let (su, sv) = alpha_satds(
                    backend,
                    (&u_ac, dc_u),
                    (&v_ac, dc_v),
                    &luma_diff,
                    (w, h),
                    max_sample,
                );
                let best_u = (-8..=8i32)
                    .filter(|&a| a != 0)
                    .min_by_key(|&a| su[(a + 8) as usize]);
                let best_v = (-8..=8i32)
                    .filter(|&a| a != 0)
                    .min_by_key(|&a| sv[(a + 8) as usize]);
                assert_eq!(best_u, Some(scale_u), "{bits}b {w}x{h} u");
                assert_eq!(best_v, Some(scale_v), "{bits}b {w}x{h} v");
                let dims = crate::kernels::BlockDims::new(w, h).unwrap();
                for (plane, dc, scores) in [(&u, dc_u, &su), (&v, dc_v, &sv)] {
                    for alpha in -8..=8i32 {
                        let pred = make_plane(dc, alpha);
                        let exact =
                            crate::kernels::satd_with(backend, (plane, w), (&pred, w), dims);
                        assert_eq!(
                            scores[(alpha + 8) as usize],
                            exact,
                            "{bits}b {w}x{h} alpha={alpha}"
                        );
                    }
                }
            }
        }
    }
}
