// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Joint luma fits for the three CfL filters in § 7.13.5.

use super::distortion::{load4x4, load8x2, rows4x4};
use super::motion::{load8, store16};
use crate::encoder_syntax::{CFL_FILTERS_420, CFL_FILTERS_422};
use crate::frame::{SourceFrame, SourcePlanes};
use fearless_simd::{Simd, i16x8, i16x16, i32x4, i32x8, prelude::*, u16x8, u16x16, u32x4, u32x8};
use splot_core::simd::{SimdBackend, lanes_from_fn};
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

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn butterfly4<S: Simd, V: SimdInt<S>>([a, b, c, d]: [V; 4]) -> [V; 4] {
    let (s0, d0, s1, d1) = (a + b, a - b, c + d, c - d);
    [s0 + s1, d0 + d1, s0 - s1, d0 - d1]
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn butterfly8<S: Simd>(v: [i32x8<S>; 8]) -> [i32x8<S>; 8] {
    let [a0, a1, a2, a3] = butterfly4([v[0], v[1], v[2], v[3]]);
    let [b0, b1, b2, b3] = butterfly4([v[4], v[5], v[6], v[7]]);
    [
        a0 + b0,
        a1 + b1,
        a2 + b2,
        a3 + b3,
        a0 - b0,
        a1 - b1,
        a2 - b2,
        a3 - b3,
    ]
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn transpose_8x8<S: Simd>(v: [i32x8<S>; 8]) -> [i32x8<S>; 8] {
    let (a0, b0) = v[0].split();
    let (a1, b1) = v[1].split();
    let (a2, b2) = v[2].split();
    let (a3, b3) = v[3].split();
    let (c0, d0) = v[4].split();
    let (c1, d1) = v[5].split();
    let (c2, d2) = v[6].split();
    let (c3, d3) = v[7].split();
    let at = splot_recon::transpose4([a0, a1, a2, a3]);
    let bt = splot_recon::transpose4([b0, b1, b2, b3]);
    let ct = splot_recon::transpose4([c0, c1, c2, c3]);
    let dt = splot_recon::transpose4([d0, d1, d2, d3]);
    [
        at[0].combine(ct[0]),
        at[1].combine(ct[1]),
        at[2].combine(ct[2]),
        at[3].combine(ct[3]),
        bt[0].combine(dt[0]),
        bt[1].combine(dt[1]),
        bt[2].combine(dt[2]),
        bt[3].combine(dt[3]),
    ]
}

trait CflTile<S: Simd, const N: usize>: SimdInt<S> {
    fn load_i16(simd: S, row: &[i16]) -> Self;
    fn splat_i32(simd: S, value: i32) -> Self;
    fn round_cfl(simd: S, x: Self) -> Self;
    fn clamp_sample(v: Self, zero: Self, max: Self) -> Self;
    fn hadamard(simd: S, rows: &mut [Self; N]);
    fn sum_abs(simd: S, rows: [Self; N]) -> u64;
    fn sum_abs_diff_sum(simd: S, a: [Self; N], b: [Self; N]) -> (u64, u64);
}

impl<S: Simd> CflTile<S, 4> for i32x4<S> {
    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    fn load_i16(simd: S, row: &[i16]) -> Self {
        Self::load_array(simd, row.as_chunks::<4>().0[0].map(i32::from))
    }

    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    fn splat_i32(simd: S, value: i32) -> Self {
        Self::splat(simd, value)
    }

    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    fn round_cfl(simd: S, x: Self) -> Self {
        (x + (Self::splat(simd, 32) + (x >> 31))) >> 6
    }

    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    fn clamp_sample(v: Self, zero: Self, max: Self) -> Self {
        v.max(zero).min(max)
    }

    #[inline(never)]
    fn hadamard(simd: S, rows: &mut [Self; 4]) {
        splot_core::in_scope!(simd, {
            *rows = butterfly4(splot_recon::transpose4(butterfly4(*rows)));
        });
    }

    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    fn sum_abs(simd: S, rows: [Self; 4]) -> u64 {
        let mut acc = u32x4::splat(simd, 0);
        for row in rows {
            acc += row.unsigned_abs();
        }
        u64::from(acc.reduce_sum())
    }

    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    fn sum_abs_diff_sum(simd: S, a: [Self; 4], b: [Self; 4]) -> (u64, u64) {
        let (mut pos, mut neg) = (u32x4::splat(simd, 0), u32x4::splat(simd, 0));
        for (x, y) in a.into_iter().zip(b) {
            pos += (x - y).unsigned_abs();
            neg += (x + y).unsigned_abs();
        }
        (u64::from(pos.reduce_sum()), u64::from(neg.reduce_sum()))
    }
}

impl<S: Simd> CflTile<S, 8> for i32x8<S> {
    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    fn load_i16(simd: S, row: &[i16]) -> Self {
        let (lo, hi) = i16x8::load_array_ref(simd, &row.as_chunks::<8>().0[0]).widen();
        lo.combine(hi)
    }

    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    fn splat_i32(simd: S, value: i32) -> Self {
        Self::splat(simd, value)
    }

    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    fn round_cfl(simd: S, x: Self) -> Self {
        (x + (Self::splat(simd, 32) + (x >> 31))) >> 6
    }

    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    fn clamp_sample(v: Self, zero: Self, max: Self) -> Self {
        v.max(zero).min(max)
    }

    #[inline(never)]
    fn hadamard(simd: S, rows: &mut [Self; 8]) {
        splot_core::in_scope!(simd, {
            *rows = butterfly8(transpose_8x8(butterfly8(*rows)));
        });
    }

    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    fn sum_abs(simd: S, rows: [Self; 8]) -> u64 {
        let mut acc = u32x8::splat(simd, 0);
        for row in rows {
            acc += row.unsigned_abs();
        }
        u64::from(acc.reduce_sum())
    }

    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    fn sum_abs_diff_sum(simd: S, a: [Self; 8], b: [Self; 8]) -> (u64, u64) {
        let (mut pos, mut neg) = (u32x8::splat(simd, 0), u32x8::splat(simd, 0));
        for (x, y) in a.into_iter().zip(b) {
            pos += (x - y).unsigned_abs();
            neg += (x + y).unsigned_abs();
        }
        (u64::from(pos.reduce_sum()), u64::from(neg.reduce_sum()))
    }
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn min_max_i16<S: Simd>(simd: S, values: &[i16]) -> (i32, i32) {
    let (mut lo, mut hi) = (i16x16::splat(simd, i16::MAX), i16x16::splat(simd, i16::MIN));
    let (chunks, tail) = values.as_chunks::<16>();
    for chunk in chunks {
        let v = i16x16::load_array_ref(simd, chunk);
        lo = lo.min(v);
        hi = hi.max(v);
    }
    let (mut min_v, mut max_v) = (i32::from(lo.reduce_min()), i32::from(hi.reduce_max()));
    for &v in tail {
        let vi = i32::from(v);
        min_v = min_v.min(vi);
        max_v = max_v.max(vi);
    }
    (min_v, max_v)
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn load_cfl_tile<S: Simd, V: CflTile<S, N>, const N: usize>(
    simd: S,
    src: &[i16],
    width: usize,
    top: usize,
    left: usize,
) -> [V; N] {
    let base = &src[top * width + left..(top + N - 1) * width + left + N];
    lanes_from_fn(
        #[inline(always)]
        |r| V::load_i16(simd, &base[r * width..]),
    )
}

#[cold]
fn alpha_satds_clipped<S: Simd, V: CflTile<S, N>, const N: usize>(
    simd: S,
    (ac, dc): (&[i16], i32),
    luma_diff: &[i16],
    (width, height): (usize, usize),
    (min_l, max_l, max_sample): (i32, i32, i32),
    satds: &mut [u64; 17],
) {
    splot_core::in_scope!(simd, {
        let zero = V::splat_i32(simd, 0);
        let max_v = V::splat_i32(simd, max_sample);
        let dc_v = V::splat_i32(simd, dc);
        for (idx, score) in satds.iter_mut().enumerate() {
            let alpha = idx as i32 - 8;
            if alpha == 0 {
                continue;
            }
            let lo = splot_recon::math::round2_signed_i32(alpha * 32 * min_l, 11);
            let hi = splot_recon::math::round2_signed_i32(alpha * 32 * max_l, 11);
            if dc + lo.min(hi) < 0 || dc + lo.max(hi) > max_sample {
                let alpha_v = V::splat_i32(simd, alpha);
                let mut total = 0u64;
                for top in (0..height).step_by(N) {
                    for left in (0..width).step_by(N) {
                        let ac_tile = load_cfl_tile::<S, V, N>(simd, ac, width, top, left);
                        let l_tile = load_cfl_tile::<S, V, N>(simd, luma_diff, width, top, left);
                        let mut diff: [V; N] = lanes_from_fn(
                            #[inline(always)]
                            |r| {
                                let src = V::clamp_sample(dc_v + ac_tile[r], zero, max_v);
                                let d = V::round_cfl(simd, l_tile[r] * alpha_v);
                                let pred = V::clamp_sample(dc_v + d, zero, max_v);
                                src - pred
                            },
                        );
                        V::hadamard(simd, &mut diff);
                        total += V::sum_abs(simd, diff);
                    }
                }
                *score = total;
            }
        }
    });
}

fn alpha_satds_tiles<S: Simd, V: CflTile<S, N>, const N: usize>(
    simd: S,
    (u_ac, dc_u): (&[i16], i32),
    (v_ac, dc_v): (&[i16], i32),
    luma_diff: &[i16],
    (width, height): (usize, usize),
    (min_l, max_l, max_sample): (i32, i32, i32),
) -> ([u64; 17], [u64; 17]) {
    splot_core::in_scope!(simd, {
        let (mut satds_u, mut satds_v) = ([0u64; 17], [0u64; 17]);
        for top in (0..height).step_by(N) {
            for left in (0..width).step_by(N) {
                let hl = load_cfl_tile::<S, V, N>(simd, luma_diff, width, top, left);
                let mut hu = load_cfl_tile::<S, V, N>(simd, u_ac, width, top, left);
                let mut hv = load_cfl_tile::<S, V, N>(simd, v_ac, width, top, left);
                V::hadamard(simd, &mut hu);
                V::hadamard(simd, &mut hv);
                satds_u[8] += V::sum_abs(simd, hu);
                satds_v[8] += V::sum_abs(simd, hv);
                let mut hx = hl;
                for alpha in 1..=8usize {
                    let mut hd = lanes_from_fn(
                        #[inline(always)]
                        |r| V::round_cfl(simd, hx[r]),
                    );
                    V::hadamard(simd, &mut hd);
                    for (h, satds) in [(&hu, &mut satds_u), (&hv, &mut satds_v)] {
                        let (pos, neg) = V::sum_abs_diff_sum(simd, *h, hd);
                        satds[8 + alpha] += pos;
                        satds[8 - alpha] += neg;
                    }
                    if alpha < 8 {
                        for (x, l) in hx.iter_mut().zip(hl) {
                            *x += l;
                        }
                    }
                }
            }
        }
        let max_delta =
            splot_recon::math::round2_signed_i32(256 * min_l.abs().max(max_l.abs()), 11);
        if super::BlockDims::new(width, height).is_ok() {
            for (ac, dc, satds) in [(u_ac, dc_u, &mut satds_u), (v_ac, dc_v, &mut satds_v)] {
                if dc - max_delta < 0 || dc + max_delta > max_sample {
                    alpha_satds_clipped::<S, V, N>(
                        simd,
                        (ac, dc),
                        luma_diff,
                        (width, height),
                        (min_l, max_l, max_sample),
                        satds,
                    );
                }
            }
        }
        (satds_u, satds_v)
    })
}

/// Scores explicit CfL `alpha in -8..=8` (`index = alpha + 8`, so `8` is `0`)
/// for both chroma planes in a single non-generic Walsh-Hadamard pass over
/// `u_ac = U - dc_u`, `v_ac = V - dc_v`, and `luma_diff = L_q3 - average_q3`,
/// falling back to clipped pixel-domain SATD for any `(plane, alpha)` pair that
/// can saturate `[0, max_sample]`.
#[inline(never)]
pub(crate) fn alpha_satds(
    backend: Option<SimdBackend>,
    u: (&[i16], i32),
    v: (&[i16], i32),
    luma_diff: &[i16],
    size: (usize, usize),
    max_sample: i32,
) -> ([u64; 17], [u64; 17]) {
    let (width, height) = size;
    let tile = super::distortion::satd_tile(width, height);
    super::encode_simd!(backend, simd => {
        let (min_l, max_l) = min_max_i16(simd, &luma_diff[..width * height]);
        if tile == 8 {
            alpha_satds_tiles::<_, i32x8<_>, 8>(
                simd,
                u,
                v,
                luma_diff,
                size,
                (min_l, max_l, max_sample),
            )
        } else {
            alpha_satds_tiles::<_, i32x4<_>, 4>(
                simd,
                u,
                v,
                luma_diff,
                size,
                (min_l, max_l, max_sample),
            )
        }
    })
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn map_block16<S: Simd, T: ReconSample, D: Copy + Default>(
    simd: S,
    (src, stride): (&[T], usize),
    dst: &mut [D],
    (w, h): (usize, usize),
    mut emit: impl FnMut(u16x16<S>, &mut [D; 16]),
) {
    if w == 4 && h.is_multiple_of(4) {
        for (rows, out) in src
            .chunks(4 * stride)
            .take(h / 4)
            .zip(dst.as_chunks_mut::<16>().0)
        {
            emit(load4x4(simd, rows4x4(rows, stride)), out);
        }
    } else if w == 8 && h.is_multiple_of(2) {
        for (rows, out) in src
            .chunks(2 * stride)
            .take(h / 2)
            .zip(dst.as_chunks_mut::<16>().0)
        {
            emit(load8x2(simd, rows, stride), out);
        }
    } else {
        for (row, out) in src.chunks(stride).take(h).zip(dst.chunks_exact_mut(w)) {
            let (chunks, tail) = row[..w].as_chunks::<16>();
            for (s, d) in chunks.iter().zip(out.as_chunks_mut::<16>().0) {
                emit(T::lanes(simd, s), d);
            }
            if !tail.is_empty() {
                let mut src_buf = [T::default(); 16];
                let mut dst_buf = [D::default(); 16];
                src_buf[..tail.len()].copy_from_slice(tail);
                emit(T::lanes(simd, &src_buf), &mut dst_buf);
                out[chunks.len() * 16..].copy_from_slice(&dst_buf[..tail.len()]);
            }
        }
    }
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn attenuate_16<S: Simd>(
    simd: S,
    samples: u16x16<S>,
    dc: i32x8<S>,
    scale: i32x8<S>,
    max: i32x8<S>,
) -> u16x16<S> {
    let zero = i32x8::splat(simd, 0);
    let bias = i32x8::splat(simd, 256);
    let step = {
        #[inline(always)]
        |v: u32x8<S>| {
            let p = v.cast_signed();
            (dc + (((p - dc) * scale + bias) >> 9))
                .max(zero)
                .min(max)
                .cast_unsigned()
        }
    };
    let (lo, hi) = samples.widen();
    step(lo).relaxed_narrow(step(hi))
}

/// Attenuates strided `src` around `dc` by `scale_q9 / 512` into row-major
/// `dst`, clamping each sample to `0..=max_sample`.
#[inline(never)]
pub(crate) fn attenuate_block<T: ReconSample>(
    backend: Option<SimdBackend>,
    src: (&[T], usize),
    dst: &mut [T],
    size: (usize, usize),
    dc: i32,
    scale_q9: i32,
    max_sample: i32,
) {
    if size.0 == 0 || size.1 == 0 {
        return;
    }
    super::encode_simd!(backend, simd => {
        let (dc_v, scale_v, max_v) = (
            i32x8::splat(simd, dc),
            i32x8::splat(simd, scale_q9),
            i32x8::splat(simd, max_sample),
        );
        map_block16(
            simd,
            src,
            dst,
            size,
            #[inline(always)]
            |v, out| store16(attenuate_16(simd, v, dc_v, scale_v, max_v), out),
        );
    });
}

/// Geometry and filter parameters for [`prepare_cfl_ac`].
#[derive(Clone, Copy)]
pub(crate) struct CflDownsample {
    pub(crate) origin: (usize, usize),
    pub(crate) size: (usize, usize),
    pub(crate) luma_size: (usize, usize),
    pub(crate) sub: (usize, usize),
    pub(crate) filter: usize,
    pub(crate) average_q3: i32,
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn filter_row_taps<S: Simd>([prev, centre, right]: [u16x8<S>; 3], [a, b, c]: [i32; 3]) -> u16x8<S> {
    prev * (a as u16) + centre * (b as u16) + right * (c as u16)
}

/// Single CfL downsampled luma sample in Q3 at chroma coordinate `(cx, cy)`.
#[inline(never)]
pub(crate) fn luma_q3_sample<T: ReconSample>(
    (luma, luma_stride): (&[T], usize),
    (lw, lh): (usize, usize),
    (sub_x, sub_y): (usize, usize),
    filter: usize,
    (cx, cy): (usize, usize),
    (clamp_x, clamp_y, min_ref_y): (bool, bool, isize),
) -> i32 {
    let max_x = lw.saturating_sub(1);
    let max_y = lh.saturating_sub(1);
    let lx = (cx.min(max_x >> sub_x) << sub_x) as isize;
    let ly = (cy.min(max_y >> sub_y) << sub_y) as isize;
    let clamp_rx = |x: isize| x.clamp(0, max_x as isize) as usize;
    let clamp_ry = |y: isize| y.max(min_ref_y).clamp(0, max_y as isize) as usize;
    if sub_x == 0 && sub_y == 0 {
        return i32::from(luma[clamp_ry(ly) * luma_stride + clamp_rx(lx)].to_u16()) << 3;
    }
    let eff_dx = |dx: isize| if clamp_x { dx.max(0) } else { dx };
    let eff_dy = |dy: isize| if clamp_y { dy.max(0) } else { dy };
    let row_sum = |ry: usize, weights: [i32; 3]| -> i32 {
        let row = &luma[ry * luma_stride..];
        let mut acc = 0i32;
        for (dx, w) in [-1isize, 0, 1].into_iter().zip(weights) {
            acc += w * i32::from(row[clamp_rx(lx + eff_dx(dx))].to_u16());
        }
        acc
    };
    if sub_y == 0 {
        return row_sum(clamp_ry(ly), CFL_FILTERS_422[filter]);
    }
    let mut sum = 0i32;
    for (dy, row_w) in [-1isize, 0, 1].into_iter().zip(CFL_FILTERS_420[filter]) {
        sum += row_sum(clamp_ry(ly + eff_dy(dy)), row_w);
    }
    sum
}

#[cold]
fn downsample_edge<T: ReconSample>(
    luma: (&[T], usize),
    cfg: CflDownsample,
    out: &mut [i16],
    col_start: usize,
    col_len: usize,
) {
    let (x, y) = cfg.origin;
    let (w, h) = cfg.size;
    let (lw, lh) = cfg.luma_size;
    let (sub_x, sub_y) = cfg.sub;
    let (max_x, max_y) = (lw.saturating_sub(1), lh.saturating_sub(1));
    for r in 0..h {
        let cy = y + r;
        let ly = cy.min(max_y >> sub_y) << sub_y;
        let clamp_y = r == 0 || ly.is_multiple_of(64);
        for col in col_start..col_start + col_len {
            let cx = x + col;
            let lx = cx.min(max_x >> sub_x) << sub_x;
            let clamp_x = col == 0 || lx.is_multiple_of(64);
            let q3 = luma_q3_sample(
                luma,
                (lw, lh),
                (sub_x, sub_y),
                cfg.filter,
                (cx, cy),
                (clamp_x, clamp_y, 0),
            );
            out[r * w + col] = (q3 - cfg.average_q3) as i16;
        }
    }
}

#[inline(never)]
fn scale_sub_block<S: Simd, T: ReconSample>(
    simd: S,
    src: (&[T], usize),
    dst: &mut [i16],
    size: (usize, usize),
    scale: u16,
    bias: i16,
) {
    splot_core::in_scope!(simd, {
        let scale_v = u16x16::splat(simd, scale);
        let bias_v = i16x16::splat(simd, bias);
        map_block16(
            simd,
            src,
            dst,
            size,
            #[inline(always)]
            |v, out| ((v * scale_v).cast_signed() - bias_v).store_array(out),
        );
    });
}

fn load_luma_triple<S: Simd, T: ReconSample>(
    simd: S,
    (luma, luma_stride): (&[T], usize),
    ry: usize,
    lx0: usize,
    strip_w: usize,
    clamp_mask: fearless_simd::mask16x8<S>,
) -> [u16x8<S>; 3] {
    splot_core::in_scope!(simd, {
        let row = &luma[ry * luma_stride..];
        let lo = load8(simd, &row[lx0..]);
        let hi = if strip_w == 8 {
            load8(simd, &row[lx0 + 8..])
        } else {
            lo
        };
        let (mid, right) = lo.deinterleave(hi);
        let edge = u16x8::splat(simd, row[lx0.saturating_sub(1)].to_u16());
        let prev = clamp_mask.select(mid, simd.slide_u16x8::<7>(edge, right));
        [prev, mid, right]
    })
}

fn downsample_luma_diff<S: Simd, T: ReconSample>(
    simd: S,
    luma: (&[T], usize),
    cfg: CflDownsample,
    out: &mut [i16],
) {
    splot_core::in_scope!(simd, {
        let (x, y) = cfg.origin;
        let (w, h) = cfg.size;
        let (lw, lh) = cfg.luma_size;
        let (sub_x, sub_y) = cfg.sub;
        if sub_x == 0 && sub_y == 0 {
            downsample_edge(luma, cfg, out, 0, w);
            return;
        }
        let max_y = lh.saturating_sub(1);
        let avg8 = i16x8::splat(simd, cfg.average_q3 as i16);
        for c in (0..w).step_by(8) {
            let strip_w = (w - c).min(8);
            let lx0 = 2 * (x + c);
            if sub_x == 1 && ((strip_w == 8 && lx0 + 16 <= lw) || (strip_w == 4 && lx0 + 8 <= lw)) {
                let clamp_mask = u16x8::load_array(
                    simd,
                    core::array::from_fn(|k| {
                        u16::from(c + k == 0 || (x + c + k).is_multiple_of(32))
                    }),
                )
                .simd_ne(0);
                let load_triple =
                    |ry: usize| load_luma_triple(simd, luma, ry, lx0, strip_w, clamp_mask);
                let [upper, centre, lower] = CFL_FILTERS_420[cfg.filter];
                let weights_422 = CFL_FILTERS_422[cfg.filter];
                let mut prev_row: Option<(usize, [u16x8<S>; 3])> = None;
                for r in 0..h {
                    let filtered = if sub_y == 0 {
                        filter_row_taps(load_triple((y + r).min(max_y)), weights_422)
                    } else {
                        let ly = (y + r).min(max_y >> 1) << 1;
                        let clamp_y = r == 0 || ly.is_multiple_of(64);
                        let ry_up = if clamp_y { ly } else { ly.saturating_sub(1) };
                        let ry_dn = (ly + 1).min(max_y);
                        let mid = load_triple(ly);
                        let above = if ry_up == ly {
                            mid
                        } else if let Some((py, cached)) = prev_row
                            && py == ry_up
                        {
                            cached
                        } else {
                            load_triple(ry_up)
                        };
                        let below = if ry_dn == ly { mid } else { load_triple(ry_dn) };
                        prev_row = Some((ry_dn, below));
                        filter_row_taps(above, upper)
                            + filter_row_taps(mid, centre)
                            + filter_row_taps(below, lower)
                    };
                    let diff = filtered.cast_signed() - avg8;
                    let dst = &mut out[r * w + c..r * w + c + strip_w];
                    if strip_w == 8 {
                        diff.store_slice(dst);
                    } else {
                        dst.copy_from_slice(&diff.as_array()[..4]);
                    }
                }
            } else {
                downsample_edge(luma, cfg, out, c, strip_w);
            }
        }
    });
}

/// Populates row-major `luma_diff = L_q3 - average_q3`, `u_ac = U - dc_u`, and
/// `v_ac = V - dc_v` for a chroma transform block.
#[inline(never)]
pub(crate) fn prepare_cfl_ac<T: ReconSample>(
    backend: Option<SimdBackend>,
    luma: (&[T], usize),
    (u_src, dc_u): ((&[T], usize), i32),
    (v_src, dc_v): ((&[T], usize), i32),
    cfg: CflDownsample,
    (luma_diff, u_ac, v_ac): (&mut [i16], &mut [i16], &mut [i16]),
) {
    let (w, h) = cfg.size;
    if w == 0 || h == 0 || cfg.luma_size.0 == 0 || cfg.luma_size.1 == 0 {
        return;
    }
    let interior_444 = cfg.sub == (0, 0)
        && cfg.origin.0 + w <= cfg.luma_size.0
        && cfg.origin.1 + h <= cfg.luma_size.1;
    super::encode_simd!(backend, simd => {
        scale_sub_block(simd, u_src, &mut u_ac[..w * h], (w, h), 1, dc_u as i16);
        scale_sub_block(simd, v_src, &mut v_ac[..w * h], (w, h), 1, dc_v as i16);
        if interior_444 {
            let (luma_slice, luma_stride) = luma;
            scale_sub_block(
                simd,
                (&luma_slice[cfg.origin.1 * luma_stride + cfg.origin.0..], luma_stride),
                &mut luma_diff[..w * h],
                (w, h),
                8,
                cfg.average_q3 as i16,
            );
        } else {
            downsample_luma_diff(simd, luma, cfg, &mut luma_diff[..w * h]);
        }
    });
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
                            if VERTICAL {
                                let [upper, centre, lower] = CFL_FILTERS_420[index];
                                filter_row_taps(above, upper)
                                    + filter_row_taps(mid, centre)
                                    + filter_row_taps(below, lower)
                            } else {
                                filter_row_taps(mid, CFL_FILTERS_422[index])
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

    fn alpha_satds_scalar(
        (u_ac, dc_u): (&[i16], i32),
        (v_ac, dc_v): (&[i16], i32),
        luma_diff: &[i16],
        (w, h): (usize, usize),
        max_sample: i32,
    ) -> ([u64; 17], [u64; 17]) {
        let dims = crate::kernels::BlockDims::new(w, h).unwrap();
        let score_plane = |ac: &[i16], dc: i32| -> [u64; 17] {
            let src: Vec<u16> = ac[..w * h]
                .iter()
                .map(|&d| (dc + i32::from(d)).clamp(0, max_sample) as u16)
                .collect();
            core::array::from_fn(|idx| {
                let alpha = idx as i32 - 8;
                let pred: Vec<u16> = luma_diff[..w * h]
                    .iter()
                    .map(|&l| {
                        let d = splot_recon::math::round2_signed_i32(alpha * 32 * i32::from(l), 11);
                        (dc + d).clamp(0, max_sample) as u16
                    })
                    .collect();
                super::super::distortion::satd_scalar(&src, w, &pred, w, dims)
            })
        };
        (score_plane(u_ac, dc_u), score_plane(v_ac, dc_v))
    }

    #[test]
    fn alpha_satds_simd_matches_scalar_all_sizes_ties_and_clipping() {
        let sizes = [
            (4, 4),
            (4, 8),
            (8, 4),
            (8, 8),
            (8, 16),
            (16, 8),
            (16, 16),
            (32, 32),
            (64, 64),
        ];
        let ties: [i16; 16] = [
            -8184, -96, -95, -33, -32, -31, -1, 0, 1, 31, 32, 33, 95, 96, 4096, 8184,
        ];
        let backends = [Some(crate::test_simd_backend()), None];
        for (bits, max_sample) in [(8u32, 255i32), (10, 1023)] {
            let dcs = [(0, max_sample), (1, max_sample - 1), (max_sample / 2, 0)];
            for &(w, h) in &sizes {
                let n = w * h;
                let raw_u = test_samples(n, bits, 0x101 ^ (w as u32) ^ ((h as u32) << 8));
                let raw_v = test_samples(n, bits, 0x202 ^ (w as u32) ^ ((h as u32) << 8));
                let rand_l: Vec<i16> = test_samples(n, bits, 0x303 ^ (w as u32))
                    .into_iter()
                    .map(|s| (i32::from(s) * 8 - max_sample * 4) as i16)
                    .collect();
                let alt_l: Vec<i16> = (0..n).map(|i| ties[i % ties.len()]).collect();
                for (luma_diff, (dc_u, dc_v)) in
                    [(&rand_l, dcs[0]), (&alt_l, dcs[1]), (&alt_l, dcs[2])]
                {
                    let u_ac: Vec<i16> = raw_u
                        .iter()
                        .map(|&s| (i32::from(s) - dc_u) as i16)
                        .collect();
                    let v_ac: Vec<i16> = raw_v
                        .iter()
                        .map(|&s| (i32::from(s) - dc_v) as i16)
                        .collect();
                    let expected = alpha_satds_scalar(
                        (&u_ac, dc_u),
                        (&v_ac, dc_v),
                        luma_diff,
                        (w, h),
                        max_sample,
                    );
                    for backend in backends {
                        assert_eq!(
                            alpha_satds(
                                backend,
                                (&u_ac, dc_u),
                                (&v_ac, dc_v),
                                luma_diff,
                                (w, h),
                                max_sample,
                            ),
                            expected,
                            "{bits}b {w}x{h} dc=({dc_u},{dc_v}) {backend:?}"
                        );
                    }
                }
            }
        }
    }

    fn make_pattern_samples<T: ReconSample>(
        len: usize,
        bits: u32,
        pattern: usize,
        seed: u32,
    ) -> Vec<T> {
        let max = (1u16 << bits) - 1;
        match pattern {
            0 => vec![T::try_from_u16(0).unwrap(); len],
            1 => vec![T::try_from_u16(max).unwrap(); len],
            2 => (0..len)
                .map(|i| T::try_from_u16([0, max][i & 1]).unwrap())
                .collect(),
            _ => test_samples(len, bits, seed)
                .into_iter()
                .map(|s| T::try_from_u16(s).unwrap())
                .collect(),
        }
    }

    fn check_attenuate<T: ReconSample + PartialEq + core::fmt::Debug>(bits: u32) {
        let max_sample = (1i32 << bits) - 1;
        let sizes = [
            (4, 4),
            (4, 8),
            (8, 4),
            (8, 8),
            (8, 16),
            (16, 8),
            (16, 16),
            (32, 32),
            (64, 64),
            (3, 5),
            (7, 9),
            (13, 4),
            (19, 7),
        ];
        for (idx, &(w, h)) in sizes.iter().enumerate() {
            let stride = w + (idx % 5) * 3;
            let src = make_pattern_samples::<T>(stride * h, bits, idx % 4, 0x4400 + idx as u32);
            for q8 in [0u32, 1, 128, 255] {
                let scale_q9 = 512 - i32::from(q8.min(255) as u8);
                for dc in [0, 1, max_sample / 2, max_sample - 1, max_sample] {
                    let mut expected = vec![T::default(); w * h];
                    for r in 0..h {
                        for c in 0..w {
                            let pred = i32::from(src[r * stride + c].to_u16());
                            let att = (dc + (((pred - dc) * scale_q9 + 256) >> 9))
                                .clamp(0, max_sample) as u16;
                            expected[r * w + c] = T::try_from_u16(att).unwrap();
                        }
                    }
                    for backend in [Some(crate::test_simd_backend()), None] {
                        let mut actual = vec![T::default(); w * h];
                        attenuate_block(
                            backend,
                            (&src, stride),
                            &mut actual,
                            (w, h),
                            dc,
                            scale_q9,
                            max_sample,
                        );
                        assert_eq!(
                            actual, expected,
                            "{bits}b {w}x{h} stride={stride} q8={q8} dc={dc} {backend:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn attenuate_block_simd_matches_scalar() {
        check_attenuate::<u8>(8);
        check_attenuate::<u16>(10);
    }

    fn check_prepare_cfl_ac<T: ReconSample>(bits: u32) {
        let max_sample = (1i32 << bits) - 1;
        let cases = [
            ((11, 9), (0, 0), (4, 4)),
            ((35, 27), (12, 8), (8, 8)),
            ((67, 65), (28, 28), (8, 16)),
            ((75, 71), (32, 32), (16, 8)),
            ((136, 136), (28, 28), (16, 16)),
            ((136, 136), (60, 60), (8, 4)),
            ((136, 136), (0, 0), (32, 32)),
            ((136, 136), (0, 0), (64, 64)),
            ((136, 136), (32, 0), (4, 8)),
        ];
        for (ci, &((lw, lh), (x, y), (w, h))) in cases.iter().enumerate() {
            let luma_stride = lw + (ci % 4) * 5;
            let u_stride = w + 3;
            let v_stride = w + 5;
            let luma = make_pattern_samples::<T>(luma_stride * lh, bits, ci % 4, 0x700 + ci as u32);
            let u_src =
                make_pattern_samples::<T>(u_stride * h, bits, (ci + 1) % 4, 0x800 + ci as u32);
            let v_src =
                make_pattern_samples::<T>(v_stride * h, bits, (ci + 2) % 4, 0x900 + ci as u32);
            let (dc_u, dc_v, average_q3) = (max_sample / 3, max_sample, max_sample * 4);
            for sub in [(0, 0), (1, 0), (1, 1)] {
                for filter in 0..3usize {
                    let cfg = CflDownsample {
                        origin: (x, y),
                        size: (w, h),
                        luma_size: (lw, lh),
                        sub,
                        filter,
                        average_q3,
                    };
                    let (max_x, max_y) = (lw - 1, lh - 1);
                    let mut exp_l = vec![0i16; w * h];
                    let mut exp_u = vec![0i16; w * h];
                    let mut exp_v = vec![0i16; w * h];
                    for r in 0..h {
                        let cy = y + r;
                        let ly = cy.min(max_y >> sub.1) << sub.1;
                        let clamp_y = r == 0 || ly.is_multiple_of(64);
                        for c in 0..w {
                            let cx = x + c;
                            let lx = cx.min(max_x >> sub.0) << sub.0;
                            let clamp_x = c == 0 || lx.is_multiple_of(64);
                            let q3 = luma_q3_sample(
                                (&luma, luma_stride),
                                (lw, lh),
                                sub,
                                filter,
                                (cx, cy),
                                (clamp_x, clamp_y, 0),
                            );
                            exp_l[r * w + c] = (q3 - average_q3) as i16;
                            exp_u[r * w + c] =
                                (i32::from(u_src[r * u_stride + c].to_u16()) - dc_u) as i16;
                            exp_v[r * w + c] =
                                (i32::from(v_src[r * v_stride + c].to_u16()) - dc_v) as i16;
                        }
                    }
                    for backend in [Some(crate::test_simd_backend()), None] {
                        let (mut got_l, mut got_u, mut got_v) =
                            (vec![0i16; w * h], vec![0i16; w * h], vec![0i16; w * h]);
                        prepare_cfl_ac(
                            backend,
                            (&luma, luma_stride),
                            ((&u_src, u_stride), dc_u),
                            ((&v_src, v_stride), dc_v),
                            cfg,
                            (&mut got_l, &mut got_u, &mut got_v),
                        );
                        assert_eq!(
                            (got_l, got_u, got_v),
                            (exp_l.clone(), exp_u.clone(), exp_v.clone()),
                            "{bits}b ({lw}x{lh}) @({x},{y}) {w}x{h} sub={sub:?} f={filter} {backend:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn prepare_cfl_ac_simd_matches_scalar_across_formats_filters_and_boundaries() {
        check_prepare_cfl_ac::<u8>(8);
        check_prepare_cfl_ac::<u16>(10);
    }
}
