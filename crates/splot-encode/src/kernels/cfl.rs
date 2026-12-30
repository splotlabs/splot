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
    if width < 8 || height < 8 || width == luma.width() {
        return [0; 3];
    }
    match frame.planes() {
        SourcePlanes::Eight(planes) => plane_costs(backend, planes, luma, chroma),
        SourcePlanes::Ten(planes) => plane_costs(backend, planes, luma, chroma),
    }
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
    if luma.width() == width {
        return [0; 3];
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
                            let l = i128::from(crate::cfl_filter::luma_at(
                                source,
                                luma.width(),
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
}
