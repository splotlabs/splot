// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Data-driven intra prediction primitive.

use crate::intra_dc_math::{
    IntraLaneSample, load_lanes, store_lanes, validate_intra_edge_samples, validate_output_shape,
    validate_sample_type,
};
use fearless_simd::{
    Bytes as _, Simd, SimdBase, i16x16, i32x8, u8x16, u8x32, u16x8, u16x16, u32x8,
};

use crate::{BitDepth, IntraRectBlockSize, ReconError, ReconSample, Result};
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
    /// Creates a prepared DIP edge set.
    pub const fn new(left: &'a [T], above: &'a [T], top_left: T) -> Self {
        Self {
            left,
            above,
            top_left,
        }
    }

    /// Returns prepared left edge samples.
    pub const fn left_samples(self) -> &'a [T] {
        self.left
    }

    /// Returns prepared above edge samples.
    pub const fn above_samples(self) -> &'a [T] {
        self.above
    }
}

#[cfg(test)]
pub(crate) fn predict_intra_dip_rect_into<T: ReconSample>(
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    dip_mode: usize,
    dip_transpose: bool,
    edges: IntraDipEdges<'_, T>,
    output: &mut [T],
    stride_samples: usize,
) -> Result<()> {
    predict_intra_dip_rect_into_with(
        crate::test_backend(),
        bit_depth,
        size,
        dip_mode,
        dip_transpose,
        edges,
        output,
        stride_samples,
    )
}

/// Writes rectangular DIP intra prediction into caller storage using `backend`.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
#[expect(clippy::too_many_arguments)]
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
    let Some(rows) = DIP_ROW_WEIGHTS[usize::from(dip_transpose)].get(dip_mode) else {
        return Err(ReconError::InvalidParameter {
            context: "UnsupportedIntraDipMode",
        });
    };
    let extended = |edge: &[T], len: usize| edge.len().clamp(len, len + (len >> 2));
    validate_intra_edge_samples(edges.left, extended(edges.left, size.height()), bit_depth)?;
    validate_intra_edge_samples(edges.above, extended(edges.above, size.width()), bit_depth)?;
    validate_intra_edge_samples(core::slice::from_ref(&edges.top_left), 1, bit_depth)?;
    validate_output_shape(
        size,
        output.len(),
        stride_samples,
        "DIP intra prediction output buffer length",
    )?;
    let features = dip_features(size, edges, dip_transpose);
    let block = DipBlock {
        size,
        max: i32::from(bit_depth.max_sample()),
        stride: stride_samples,
    };
    let shape_error = || ReconError::ArithmeticOverflow {
        context: "DIP intra prediction output shape",
    };
    macro_rules! predict {
        ($view:ident, $view_mut:ident) => {
            if let (Some(left), Some(above), Some(output)) = (
                T::$view(edges.left),
                T::$view(edges.above),
                T::$view_mut(output),
            ) {
                return splot_core::with_simd!(backend, simd => {
                    predict_dip_samples(simd, block, &features, rows, left, above, output)
                })
                .ok_or_else(shape_error);
            }
        };
    }
    predict!(u8_slice, u8_slice_mut);
    predict!(u16_slice, u16_slice_mut);
    Err(shape_error())
}

#[derive(Clone, Copy)]
struct DipBlock {
    size: IntraRectBlockSize,
    max: i32,
    stride: usize,
}

#[inline]
fn predict_dip_samples<S: Simd, P: IntraLaneSample>(
    simd: S,
    block: DipBlock,
    features: &[u32; DIP_FEATURE_PAIRS],
    rows: &[[[i16; 16]; DIP_FEATURE_PAIRS]; DIP_GRID_SIDE],
    left: &[P],
    above: &[P],
    output: &mut [P],
) -> Option<()> {
    splot_core::in_scope!(simd, {
        let inputs = (features, rows, left, above);
        match block.size.log2_width() {
            2 => dip_bands::<S, P, 4, 1>(simd, block, inputs, output),
            3 => dip_bands::<S, P, 8, 1>(simd, block, inputs, output),
            4 => dip_bands::<S, P, 16, 1>(simd, block, inputs, output),
            5 => dip_bands::<S, P, 32, 2>(simd, block, inputs, output),
            _ => dip_bands::<S, P, 64, 4>(simd, block, inputs, output),
        }
    })
}

fn dip_features<T: ReconSample>(
    size: IntraRectBlockSize,
    edges: IntraDipEdges<'_, T>,
    dip_transpose: bool,
) -> [u32; DIP_FEATURE_PAIRS] {
    let above = dip_averages(edges.above, size.width(), size.log2_width());
    let left = dip_averages(edges.left, size.height(), size.log2_height());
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
        pack(y[3], x[4]),
        u32::from(y[4]),
    ]
}

fn dip_averages<T: ReconSample>(samples: &[T], block_len: usize, log2_len: u8) -> [u16; 5] {
    #[inline]
    fn group_sums<T: ReconSample, const N: usize>(samples: &[T]) -> [i32; 5] {
        let value = |sample: &T| i32::from(sample.to_u16());
        let sum = |group: &[T; N]| group.iter().map(value).sum::<i32>();
        let (groups, rest) = samples.as_chunks::<N>();
        let Some(head) = groups.first_chunk::<4>() else {
            return [0; 5];
        };
        let last = if let Some(group) = groups.get(4) {
            sum(group)
        } else {
            let repeat = samples.last().map_or(0, value);
            rest.iter().map(value).sum::<i32>() + (N - rest.len()) as i32 * repeat
        };
        let [a, b, c, d] = head.each_ref().map(sum);
        [a, b, c, d, last]
    }
    let sums = match block_len >> 2 {
        1 => group_sums::<T, 1>(samples),
        2 => group_sums::<T, 2>(samples),
        4 => group_sums::<T, 4>(samples),
        8 => group_sums::<T, 8>(samples),
        _ => group_sums::<T, 16>(samples),
    };
    let group_log2 = log2_len - 2;
    let round = (block_len >> 3) as i32;
    sums.map(|sum| ((sum + round) >> group_log2) as u16)
}

static DIP_ROW_WEIGHTS: [[[[[i16; 16]; DIP_FEATURE_PAIRS]; DIP_GRID_SIDE]; DIP_MODE_COUNT]; 2] =
    dip_row_weights();

const DIP_FEATURE_PAIRS: usize = DIP_FEATURE_COUNT.div_ceil(2);

#[expect(clippy::large_stack_arrays)]
const fn dip_row_weights() -> [[[[[i16; 16]; DIP_FEATURE_PAIRS]; DIP_GRID_SIDE]; DIP_MODE_COUNT]; 2]
{
    let mut table = [[[[[0i16; 16]; DIP_FEATURE_PAIRS]; DIP_GRID_SIDE]; DIP_MODE_COUNT]; 2];
    let mut transpose = 0;
    while transpose < 2 {
        let mut mode = 0;
        while mode < DIP_MODE_COUNT {
            let mut iy = 0;
            while iy < DIP_GRID_SIDE {
                let mut gx = 0;
                while gx < DIP_GRID_SIDE {
                    let index = if transpose == 1 {
                        gx * DIP_GRID_SIDE + iy
                    } else {
                        iy * DIP_GRID_SIDE + gx
                    };
                    let weights = &splot_tables::tables::loop_restoration::DIP_WEIGHTS[mode][index];
                    let mut feature = 0;
                    while feature < DIP_FEATURE_COUNT {
                        table[transpose][mode][iy][feature / 2][2 * gx + feature % 2] =
                            weights[feature] as i16;
                        feature += 1;
                    }
                    gx += 1;
                }
                iy += 1;
            }
            mode += 1;
        }
        transpose += 1;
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
    let mut up = 0;
    while up < 4 {
        let mut lane = 0;
        while lane < 16 {
            let w1 = (lane & ((1 << up) - 1)) + 1;
            table[up][0][lane] = ((1 << up) - w1) as u16;
            table[up][1][lane] = w1 as u16;
            lane += 1;
        }
        up += 1;
    }
    table
};

static DIP_POINT_INDEX: [[[u8; 32]; 4]; 2] = {
    let mut table = [[[0u8; 32]; 4]; 2];
    let mut class = 0;
    while class < 2 {
        let mut k = 0;
        while k < 4 {
            let mut byte = 0;
            while byte < 32 {
                let x = 16 * k + (byte % 16) / 2 + 8 * (byte / 16);
                let point = (x >> (class + 2)) % 8;
                table[class][k][byte] = (2 * point + byte % 2) as u8;
                byte += 1;
            }
            k += 1;
        }
        class += 1;
    }
    table
};
#[cfg(test)]
mod tests {
    use super::*;

    fn rs(lw: u8, lh: u8) -> IntraRectBlockSize {
        IntraRectBlockSize::new(lw, lh).unwrap()
    }

    fn spec_dip(
        (w, h, max): (usize, usize, i32),
        (mode, tr): (usize, bool),
        left: &[u16],
        above: &[u16],
        tl: u16,
    ) -> Vec<i32> {
        let avg = |edge: &[u16], n: usize| -> [i32; 5] {
            let d = n >> 2;
            core::array::from_fn(|i| {
                ((0..d).map(|j| i32::from(edge[i * d + j])).sum::<i32>() + (d as i32 >> 1))
                    / d as i32
            })
        };
        let (first, second) = if tr {
            (avg(left, h), avg(above, w))
        } else {
            (avg(above, w), avg(left, h))
        };
        let mut f = [i32::from(tl); 11];
        for i in 0..4 {
            (f[i + 1], f[i + 5]) = (first[i], second[i]);
        }
        (f[9], f[10]) = (first[4], second[4]);
        let mut grid = [[0i32; 8]; 8];
        for i in 0..8 {
            for j in 0..8 {
                let ws = &splot_tables::tables::loop_restoration::DIP_WEIGHTS[mode][i * 8 + j];
                let v = (((0..11).map(|k| ws[k] * f[k]).sum::<i32>() + 512) >> 10).clamp(0, max);
                if tr {
                    grid[j][i] = v;
                } else {
                    grid[i][j] = v;
                }
            }
        }
        let (ux, uy, dx, dy) = (
            (w / 8).max(1),
            (h / 8).max(1),
            (8 / w).max(1),
            (8 / h).max(1),
        );
        let mut horz = vec![vec![0i32; w]; 8];
        for i in 0..h.min(8) {
            let y = (i + 1) * uy - 1;
            for j in 0..w.min(8) {
                let (p0, p1) = (
                    if j == 0 {
                        i32::from(left[y])
                    } else {
                        grid[i * dy][(j - 1) * dx]
                    },
                    grid[i * dy][j * dx],
                );
                for k in 0..ux {
                    let w1 = (k + 1) as i32;
                    horz[i][j * ux + k] = ((ux as i32 - w1) * p0 + w1 * p1) / ux as i32;
                }
            }
        }
        let mut pred = vec![0i32; w * h];
        for x in 0..w {
            for i in 0..h.min(8) {
                let (p0, p1) = (
                    if i == 0 {
                        i32::from(above[x])
                    } else {
                        horz[i - 1][x]
                    },
                    horz[i][x],
                );
                for k in 0..uy {
                    let w1 = (k + 1) as i32;
                    pred[(i * uy + k) * w + x] = ((uy as i32 - w1) * p0 + w1 * p1) / uy as i32;
                }
            }
        }
        pred
    }

    #[test]
    fn dip_matches_spec_short_edges_and_validation() {
        fn check<T: ReconSample + TryFrom<u16>>(bd: BitDepth) {
            let (max, mut state) = (bd.max_sample(), 0x1234_5678_9abc_def0u64);
            let mut next = |bound: u16| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                ((state >> 33) as u32 % (u32::from(bound) + 1)) as u16
            };
            for (lw, lh) in (2..=6).flat_map(|w| (2..=6).map(move |h| (w, h))) {
                let size = rs(lw, lh);
                let (w, h) = (size.width(), size.height());
                for pat in 0..6 {
                    let mut sample = |i: usize| match pat {
                        0 => max,
                        1 => 0,
                        2 => [max, 0][i % 2],
                        _ => next(max),
                    };
                    let (left, above, tl): (Vec<u16>, Vec<u16>, u16) = (
                        (0..h + h / 4).map(&mut sample).collect(),
                        (0..w + w / 4).map(&mut sample).collect(),
                        sample(1),
                    );
                    let cast = |e: &[u16]| {
                        e.iter()
                            .map(|&v| T::try_from(v).ok().unwrap())
                            .collect::<Vec<_>>()
                    };
                    let (lt, at, corner, sent) = (
                        cast(&left),
                        cast(&above),
                        T::try_from(tl).ok().unwrap(),
                        T::try_from(max / 3).ok().unwrap(),
                    );
                    for mode in 0..DIP_MODE_COUNT {
                        for tr in [false, true] {
                            let st = w + 3;
                            let mut out = vec![sent; st * h];
                            predict_intra_dip_rect_into(
                                bd,
                                size,
                                mode,
                                tr,
                                IntraDipEdges::new(&lt, &at, corner),
                                &mut out,
                                st,
                            )
                            .unwrap();
                            let want =
                                spec_dip((w, h, i32::from(max)), (mode, tr), &left, &above, tl);
                            for y in 0..h {
                                for x in 0..st {
                                    assert_eq!(
                                        i32::from(out[y * st + x].to_u16()),
                                        if x < w {
                                            want[y * w + x]
                                        } else {
                                            i32::from(max / 3)
                                        }
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        check::<u8>(BitDepth::Eight);
        check::<u16>(BitDepth::Ten);

        for (lw, lh) in [(2, 2), (3, 4), (4, 3), (5, 5), (6, 4)] {
            let size = rs(lw, lh);
            let (w, h) = (size.width(), size.height());
            let (left, above): (Vec<u8>, Vec<u8>) = (
                (0..h + h / 4).map(|i| (37 * i % 251) as u8).collect(),
                (0..w + w / 4).map(|i| (53 * i % 241) as u8).collect(),
            );
            for (ll, al) in [(h, w), (h + (h / 4).min(1), w + (w / 4).min(3))] {
                let ext = |e: &[u8], n: usize| -> Vec<u8> {
                    (0..e.len()).map(|i| e[i.min(n - 1)]).collect()
                };
                let (fl, fa) = (ext(&left, ll), ext(&above, al));
                for mode in [0, 3, 5] {
                    let (mut short, mut full) = (vec![0u8; w * h], vec![0u8; w * h]);
                    predict_intra_dip_rect_into(
                        BitDepth::Eight,
                        size,
                        mode,
                        true,
                        IntraDipEdges::new(&left[..ll], &above[..al], 90),
                        &mut short,
                        w,
                    )
                    .unwrap();
                    predict_intra_dip_rect_into(
                        BitDepth::Eight,
                        size,
                        mode,
                        true,
                        IntraDipEdges::new(&fl, &fa, 90),
                        &mut full,
                        w,
                    )
                    .unwrap();
                    assert_eq!(short, full);
                }
            }
        }
        assert_eq!(
            predict_intra_dip_rect_into(
                BitDepth::Eight,
                rs(3, 3),
                DIP_MODE_COUNT,
                false,
                IntraDipEdges::new(&[128u8; 10], &[128; 10], 128),
                &mut [0; 64],
                8
            ),
            Err(ReconError::InvalidParameter {
                context: "UnsupportedIntraDipMode"
            })
        );
        assert!(matches!(
            predict_intra_dip_rect_into(
                BitDepth::Eight,
                rs(3, 3),
                0,
                false,
                IntraDipEdges::new(&[128u8; 7], &[128; 10], 128),
                &mut [0; 64],
                8
            ),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
    }
}
