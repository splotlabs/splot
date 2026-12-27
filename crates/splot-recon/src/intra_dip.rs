// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Data-driven intra prediction primitive.

use crate::error::ovf;
use crate::intra_dc_math::{
    IntraLaneSample, load_lanes, store_lanes, validate_intra_edge_samples, validate_output_shape,
    validate_sample_type,
};
use fearless_simd::{
    Bytes as _, Select as _, Simd, SimdBase, i16x16, i32x8, u8x16, u8x32, u16x8, u16x16, u32x8,
};

use crate::{BitDepth, IntraRectBlockSize, ReconSample, Result};
use splot_core::simd::SimdBackend;

const DIP_FEATURE_COUNT: usize = 11;
const DIP_GRID_SIDE: usize = 8;
const DIP_MODE_COUNT: usize = 6;

/// Caller-provided prepared edge samples for AV2 §7.13.2.3 DIP prediction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntraDipEdges<'a, T: ReconSample> {
    left: &'a [T],
    above: &'a [T],
    top_left: T,
}

impl<'a, T: ReconSample> IntraDipEdges<'a, T> {
    crate::pub_getters! {
        "Creates a prepared DIP edge set."
        const fn new(left: &'a [T], above: &'a [T], top_left: T) -> Self => Self { left, above, top_left };
        "Returns prepared left edge samples."
        const fn left_samples(self) -> &'a [T] => self.left;
        "Returns prepared above edge samples."
        const fn above_samples(self) -> &'a [T] => self.above;
    }
}

/// Writes rectangular DIP intra prediction into caller storage using `backend`.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn predict_intra_dip_rect_into_with<T: ReconSample>(
    backend: SimdBackend,
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    dip_mode: usize,
    dip_transpose: bool,
    edges: IntraDipEdges<'_, T>,
    output: &mut [T],
    stride_samples: usize,
) -> Result<()> {
    validate_sample_type::<T>(bit_depth)?;
    let rows = DIP_ROW_WEIGHTS[usize::from(dip_transpose)]
        .get(dip_mode)
        .ok_or(crate::error::param_err("UnsupportedIntraDipMode"))?;
    let corner = core::slice::from_ref(&edges.top_left);
    let lens = [size.height(), size.width(), 1];
    for (edge, len) in [edges.left, edges.above, corner].into_iter().zip(lens) {
        let extended = edge.len().clamp(len, len + (len >> 2));
        validate_intra_edge_samples(backend, edge, extended, bit_depth)?;
    }
    validate_output_shape(
        size,
        output.len(),
        stride_samples,
        "DIP intra prediction output buffer length",
    )?;
    let block = DipBlock {
        size,
        max: i32::from(bit_depth.max_sample()),
        stride: stride_samples,
    };
    let err = || ovf("DIP intra prediction output shape");
    macro_rules! predict {
        ($view:ident, $view_mut:ident) => {
            if let (Some(left), Some(above), Some(output)) = (
                T::$view(edges.left),
                T::$view(edges.above),
                T::$view_mut(output),
            ) {
                return splot_core::with_simd!(backend, simd => {
                    let features = dip_features(simd, size, edges, dip_transpose);
                    let inputs = (&features, rows, left, above);
                    match size.log2_width() {
                        2 => dip_bands::<_, _, 4, 1>(simd, block, inputs, output),
                        3 => dip_bands::<_, _, 8, 1>(simd, block, inputs, output),
                        4 => dip_bands::<_, _, 16, 1>(simd, block, inputs, output),
                        5 => dip_bands::<_, _, 32, 2>(simd, block, inputs, output),
                        _ => dip_bands::<_, _, 64, 4>(simd, block, inputs, output),
                    }
                })
                .ok_or_else(err);
            }
        };
    }
    predict!(u8_slice, u8_slice_mut);
    predict!(u16_slice, u16_slice_mut);
    Err(err())
}

#[derive(Clone, Copy)]
struct DipBlock {
    size: IntraRectBlockSize,
    max: i32,
    stride: usize,
}

#[inline(always)]
fn dip_features<S: Simd, T: ReconSample>(
    simd: S,
    size: IntraRectBlockSize,
    edges: IntraDipEdges<'_, T>,
    dip_transpose: bool,
) -> [u32; DIP_FEATURE_PAIRS] {
    let above = dip_averages(simd, edges.above, size.log2_width());
    let left = dip_averages(simd, edges.left, size.log2_height());
    let (x, y) = if dip_transpose {
        (left, above)
    } else {
        (above, left)
    };
    let pack = |low, high| u32::from(low) | (u32::from(high) << 16);
    [
        pack(edges.top_left.to_u16(), x[0]),
        pack(x[1], x[2]),
        pack(x[3], y[0]),
        pack(y[1], y[2]),
        pack(y[3], x[7]),
        u32::from(y[7]),
    ]
}

#[inline(always)]
fn dip_averages<S: Simd, T: ReconSample>(simd: S, samples: &[T], log2_len: u8) -> [u16; 8] {
    let len = 1 << log2_len;
    let end = samples.len().min(len + len / 4);
    let repeat = samples[end - 1];
    let extension = if len < 16 {
        let mut pad = [repeat; 16];
        if len == 4 {
            pad[..4].copy_from_slice(&samples[..4]); // splot-copy-ok: replicate the final prepared edge
            return simd.split_u16x16(T::lanes(simd, &pad)).0.into();
        }
        pad[..8].copy_from_slice(&samples[..8]); // splot-copy-ok: replicate the final prepared edge
        pad[14] = samples[8.min(end - 1)];
        T::lanes(simd, &pad)
    } else {
        let extra = (end - len) as u16;
        let edge = T::lanes(simd, &samples[end - 16..].as_chunks().0[0]);
        let from_end = u16x16::from_fn(simd, |i| 16 - i as u16);
        from_end
            .simd_gt(extra)
            .select(u16x16::splat(simd, repeat.to_u16()), edge)
    };
    let head = samples.as_chunks().0;
    let load = |i: usize| T::lanes(simd, &head[i]).bitcast();
    let pairs = |v| simd.pairwise_widening_add_i16x16(v);
    let fold = |a, b| simd.relaxed_narrow_i32x8(pairs(a), pairs(b));
    let last = extension.bitcast();
    let sums = pairs(match log2_len {
        3 => last,
        4 => fold(load(0), last),
        5 => fold(fold(load(0), load(1)), fold(last, last)),
        _ => {
            let leading = fold(fold(load(0), load(1)), fold(load(2), load(3)));
            let extra = fold(last, last);
            fold(leading, fold(extra, extra))
        }
    });
    let rounded = (sums + (len >> 3) as i32) >> u32::from(log2_len - 2);
    let (a, b) = simd.split_u32x8(rounded.bitcast());
    simd.relaxed_narrow_u32x4(a, b).into()
}

static DIP_ROW_WEIGHTS: [[[[[i16; 16]; DIP_FEATURE_PAIRS]; DIP_GRID_SIDE]; DIP_MODE_COUNT]; 2] =
    dip_row_weights();

const DIP_FEATURE_PAIRS: usize = DIP_FEATURE_COUNT.div_ceil(2);

#[expect(clippy::large_stack_arrays, reason = "evaluated at compile time")]
const fn dip_row_weights() -> [[[[[i16; 16]; DIP_FEATURE_PAIRS]; DIP_GRID_SIDE]; DIP_MODE_COUNT]; 2]
{
    let mut table = [[[[[0i16; 16]; DIP_FEATURE_PAIRS]; DIP_GRID_SIDE]; DIP_MODE_COUNT]; 2];
    let mut idx = 0;
    while idx < 2 * DIP_MODE_COUNT * DIP_GRID_SIDE * DIP_GRID_SIDE {
        let (tr, rem) = (
            idx / (DIP_MODE_COUNT * DIP_GRID_SIDE * DIP_GRID_SIDE),
            idx % (DIP_MODE_COUNT * DIP_GRID_SIDE * DIP_GRID_SIDE),
        );
        let (mode, cell) = (
            rem / (DIP_GRID_SIDE * DIP_GRID_SIDE),
            rem % (DIP_GRID_SIDE * DIP_GRID_SIDE),
        );
        let (iy, gx) = (cell / DIP_GRID_SIDE, cell % DIP_GRID_SIDE);
        let src = if tr == 1 {
            gx * DIP_GRID_SIDE + iy
        } else {
            cell
        };
        let weights = &splot_tables::tables::loop_restoration::DIP_WEIGHTS[mode][src];
        let mut feat = 0;
        while feat < DIP_FEATURE_COUNT {
            table[tr][mode][iy][feat / 2][2 * gx + feat % 2] = weights[feat] as i16;
            feat += 1;
        }
        idx += 1;
    }
    table
}

type DipInputs<'a, P> = (
    &'a [u32; DIP_FEATURE_PAIRS],
    &'a [[[i16; 16]; DIP_FEATURE_PAIRS]; DIP_GRID_SIDE],
    &'a [P],
    &'a [P],
);

#[inline]
fn dip_bands<S: Simd, P: IntraLaneSample, const W: usize, const C: usize>(
    simd: S,
    DipBlock { size, max, stride }: DipBlock,
    (features, rows, left, above): DipInputs<'_, P>,
    output: &mut [P],
) -> Option<()> {
    let height = size.height();
    let up_x = W.trailing_zeros().saturating_sub(3);
    let up_y = u32::from(size.log2_height().max(3) - 3);
    let step = 1usize << up_y;
    let pairs: [i16x16<S>; DIP_FEATURE_PAIRS] =
        features.map(|pair| u32x8::splat(simd, pair).bitcast());
    let [w0, w1] = DIP_LERP_WEIGHTS[up_x as usize].map(|w| u16x16::from_slice(simd, &w));
    let mut row_start = 0;
    let mut before = if step > 1 {
        load_lanes::<S, P, W, C>(simd, above.first_chunk::<W>()?)?
    } else {
        [u16x16::splat(simd, 0); C]
    };
    let down_y = usize::from(height < DIP_GRID_SIDE) + 1;
    for band in 0..height.min(DIP_GRID_SIDE) {
        let weights = rows.get(band * down_y)?;
        let mut sum = i32x8::splat(simd, 1 << 9);
        for (pair, weight) in pairs.iter().zip(weights) {
            sum += simd.pairwise_dot_product_i16x16(*pair, i16x16::from_slice(simd, weight));
        }
        let (low, high) = simd.split_u32x8((sum >> 10).max(0).min(max).bitcast());
        let grid = simd.relaxed_narrow_u32x4(low, high);
        let sampled = if W <= 8 {
            let grid = if W == 4 {
                let even =
                    u8x16::load_array(simd, [0, 1, 4, 5, 8, 9, 12, 13, 0, 1, 4, 5, 8, 9, 12, 13]);
                simd.swizzle_dyn_u8x16(grid.bitcast(), even).bitcast()
            } else {
                grid
            };
            [simd.combine_u16x8(grid, grid); C]
        } else {
            let edge = u16x8::splat(simd, left.get((band + 1) * step - 1)?.to_u16());
            let near = simd.slide_u16x8::<7>(edge, grid);
            if W == 16 {
                let middle = (near + grid) >> 1;
                let (low, high) = simd.interleave_u16x8(middle, grid);
                [simd.combine_u16x8(low, high); C]
            } else {
                let near = simd.combine_u16x8(near, near);
                let far = simd.combine_u16x8(grid, grid);
                let indices = &DIP_POINT_INDEX[up_x as usize - 2];
                core::array::from_fn(|k| {
                    let index = u8x32::from_slice(simd, &indices[k]);
                    let near = simd.swizzle_dyn_within_blocks_u16x16(near, index);
                    let far = simd.swizzle_dyn_within_blocks_u16x16(far, index);
                    (near * w0 + far * w1) >> up_x
                })
            }
        };
        if step > 1 {
            let delta: [u16x16<S>; C] = core::array::from_fn(|k| sampled[k] - before[k]);
            let mut lerp = before.map(|a| a << up_y);
            for _ in 1..step {
                for (lerp, delta) in lerp.iter_mut().zip(delta) {
                    *lerp += delta;
                }
                let row = output.get_mut(row_start..)?.first_chunk_mut::<W>()?;
                row_start += stride;
                store_lanes::<S, P, W, C>(simd, lerp.map(|v| v >> up_y), row)?;
            }
        }
        let row = output.get_mut(row_start..)?.first_chunk_mut::<W>()?;
        row_start += stride;
        store_lanes::<S, P, W, C>(simd, sampled, row)?;
        before = sampled;
    }
    Some(())
}

static DIP_LERP_WEIGHTS: [[[u16; 16]; 2]; 4] = {
    let mut table = [[[0u16; 16]; 2]; 4];
    let mut idx = 0;
    while idx < 64 {
        let (up, lane) = (idx / 16, idx % 16);
        let w1 = (lane & ((1 << up) - 1)) + 1;
        table[up][0][lane] = ((1 << up) - w1) as u16;
        table[up][1][lane] = w1 as u16;
        idx += 1;
    }
    table
};

static DIP_POINT_INDEX: [[[u8; 32]; 4]; 2] = {
    let mut table = [[[0u8; 32]; 4]; 2];
    let mut idx = 0;
    while idx < 256 {
        let (class, k, byte) = (idx / 128, idx / 32 % 4, idx % 32);
        let point = ((16 * k + (byte % 16) / 2 + 8 * (byte / 16)) >> (class + 2)) % 8;
        table[class][k][byte] = (2 * point + byte % 2) as u8;
        idx += 1;
    }
    table
};
#[cfg(test)]
#[path = "intra_dip_oracle.rs"]
mod oracle;

#[cfg(test)]
mod tests {
    use super::oracle::spec_dip;
    use super::*;
    use BitDepth::{Eight as B8, Ten as B10};
    use IntraDipEdges as DipE;
    use predict_intra_dip_rect_into_with as dip;

    fn rs(lw: u8, lh: u8) -> IntraRectBlockSize {
        IntraRectBlockSize::new(lw, lh).unwrap()
    }

    #[test]
    fn dip_matches_spec_short_edges_and_validation() {
        fn check<T: ReconSample + TryFrom<u16>>(bd: BitDepth) {
            let (be, max, mut state) = (crate::test_backend(), bd.max_sample(), 0x1234_5678u64);
            for (lw, lh) in [(2, 2), (2, 4), (3, 3), (4, 3), (4, 4), (5, 5), (6, 4)] {
                let sz = rs(lw, lh);
                let (bw, bh, st) = (sz.width(), sz.height(), sz.width() + 3);
                for (pat, div) in [(0, 4), (1, 4), (2, 4), (3, 4), (3, 8), (3, 128)] {
                    let mut sample = |idx: usize| match pat {
                        0 => max,
                        1 => 0,
                        2 => [max, 0][idx % 2],
                        _ => (crate::lcg_next(&mut state) % (u64::from(max) + 1)) as u16,
                    };
                    let (lt, ab, tl): (Vec<u16>, Vec<u16>, u16) = (
                        (0..bh + bh / div).map(&mut sample).collect(),
                        (0..bw + bw / div).map(&mut sample).collect(),
                        sample(1),
                    );
                    let cast = |es: &[u16]| {
                        es.iter()
                            .map(|&v| T::try_from(v).ok().unwrap())
                            .collect::<Vec<_>>()
                    };
                    let (lt_t, ab_t, tl_t, sent) = (
                        cast(&lt),
                        cast(&ab),
                        T::try_from(tl).ok().unwrap(),
                        T::try_from(max / 3).ok().unwrap(),
                    );
                    for mode in 0..DIP_MODE_COUNT {
                        for tr in [false, true] {
                            let mut out = vec![sent; st * bh];
                            dip(
                                be,
                                bd,
                                sz,
                                mode,
                                tr,
                                DipE::new(&lt_t, &ab_t, tl_t),
                                &mut out,
                                st,
                            )
                            .unwrap();
                            let want = spec_dip((bw, bh, i32::from(max)), (mode, tr), &lt, &ab, tl);
                            assert!((0..bh * st).all(|idx| {
                                i32::from(out[idx].to_u16())
                                    == if idx % st < bw {
                                        want[idx / st * bw + idx % st]
                                    } else {
                                        i32::from(max / 3)
                                    }
                            }));
                        }
                    }
                }
            }
        }
        let be = crate::test_backend();
        check::<u8>(B8);
        check::<u16>(B10);
        let lt: Vec<u8> = (0..10).map(|idx| (37 * idx % 251) as u8).collect();
        let ab: Vec<u8> = (0..20).map(|idx| (53 * idx % 241) as u8).collect();
        let fl: Vec<u8> = (0..10).map(|idx| lt[idx.min(7)]).collect();
        let fa: Vec<u8> = (0..20).map(|idx| ab[idx.min(15)]).collect();
        let (mut sh, mut fu) = (vec![0u8; 128], vec![0u8; 128]);
        dip(
            be,
            B8,
            rs(4, 3),
            3,
            true,
            DipE::new(&lt[..8], &ab[..16], 90),
            &mut sh,
            16,
        )
        .unwrap();
        dip(
            be,
            B8,
            rs(4, 3),
            3,
            true,
            DipE::new(&fl, &fa, 90),
            &mut fu,
            16,
        )
        .unwrap();
        assert_eq!(sh, fu);
        assert!(
            dip(
                be,
                B8,
                rs(3, 3),
                DIP_MODE_COUNT,
                false,
                DipE::new(&[128u8; 10], &[128; 10], 128),
                &mut [0; 64],
                8
            )
            .is_err()
        );
        assert!(
            dip(
                be,
                B8,
                rs(3, 3),
                0,
                false,
                DipE::new(&[128u8; 7], &[128; 10], 128),
                &mut [0; 64],
                8
            )
            .is_err()
        );
    }
}
