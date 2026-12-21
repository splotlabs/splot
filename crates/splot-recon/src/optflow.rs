// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use fearless_simd::{
    f32x8, i16x8, i16x16, i32x8, mask16x16, prelude::*, u8x16, u16x8, u16x16, u32x8, u64x2,
};
use splot_core::simd::SimdBackend;

use crate::error::{len_err, ovf, param_err, zero_dim};
#[cfg(test)]
use crate::math::round2_signed_i32;
use crate::wide_kernels::KernelSelection;
use crate::{BitDepth, ReconSample, Result};

#[cfg(target_arch = "x86_64")]
pub(crate) mod avx512;
#[cfg(target_arch = "x86_64")]
mod x86_sums;

const GRADIENT_UNIT: usize = 16;
const MAX_LS_BITS: u32 = 26;
const MV_REFINE_PREC_BITS: u32 = 4;
const MV_DELTA_LIMIT: i32 = 1 << MV_REFINE_PREC_BITS;

/// The § 7.13.3.9 sums of up to eight units, one lane per unit.
pub type OptflowSums = [[i32; 8]; 5];

/// Reusable working storage for optical-flow motion-vector derivation.
#[derive(Debug, Default)]
pub struct OptflowScratch {
    deltas: Vec<[[i32; 2]; 2]>,
}

#[inline]
fn prepare_optflow_deltas<P: ReconSample>(
    preds: [&[P]; 2],
    starts: [usize; 2],
    (stride, [width, height], unit_size): (usize, [usize; 2], usize),
    bit_depth: BitDepth,
    distances: [i32; 2],
    scratch: &mut OptflowScratch,
) -> Result<Option<Weights>> {
    scratch.deltas.clear();
    if width == 0 || height == 0 {
        return Err(zero_dim(if width == 0 {
            "optical-flow predictor width"
        } else {
            "optical-flow predictor height"
        }));
    }
    if !width.is_multiple_of(8)
        || !height.is_multiple_of(8)
        || !(unit_size == 8 || unit_size == 4 && width == 8 && height == 8)
    {
        return Err(param_err("InvalidOptflowUnitSize"));
    }
    if stride < width {
        return Err(len_err(width, stride));
    }
    let span = (height - 1)
        .checked_mul(stride)
        .and_then(|rows| rows.checked_add(width))
        .ok_or(ovf("optical-flow predictor span"))?;
    for (pred, start) in preds.iter().zip(starts) {
        let end = start
            .checked_add(span)
            .ok_or(ovf("optical-flow predictor span"))?;
        if pred.len() < end {
            return Err(len_err(end, pred.len()));
        }
    }
    scratch
        .deltas
        .resize((width / unit_size) * (height / unit_size), [[0; 2]; 2]);
    if distances.contains(&0) {
        return Ok(None);
    }
    Ok(Some(Weights {
        distances: reduce_distances(distances),
        downshift: if P::u8_slice(&[]).is_some() {
            0
        } else {
            u32::from(bit_depth.bits().saturating_sub(8))
        },
        max: bit_depth.max_sample(),
    }))
}

/// Derives AV2 § 7.13.3.9 optical-flow deltas for each `unit_size` square using `backend`.
#[expect(clippy::too_many_arguments)]
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn derive_optflow_mv_deltas_into_with<'a, P: ReconSample>(
    backend: SimdBackend,
    preds: [&[P]; 2],
    starts: [usize; 2],
    stride: usize,
    [width, height]: [usize; 2],
    unit_size: usize,
    bit_depth: BitDepth,
    distances: [i32; 2],
    scratch: &'a mut OptflowScratch,
) -> Result<&'a [[[i32; 2]; 2]]> {
    derive_optflow_mv_deltas_into_with_kernels(
        backend,
        KernelSelection::default(),
        preds,
        starts,
        stride,
        [width, height],
        unit_size,
        bit_depth,
        distances,
        scratch,
    )
}

/// Derives AV2 § 7.13.3.9 optical-flow deltas for each `unit_size` square using `backend` and `kernels`.
#[expect(clippy::too_many_arguments)]
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn derive_optflow_mv_deltas_into_with_kernels<'a, P: ReconSample>(
    backend: SimdBackend,
    kernels: KernelSelection,
    preds: [&[P]; 2],
    starts: [usize; 2],
    stride: usize,
    [width, height]: [usize; 2],
    unit_size: usize,
    bit_depth: BitDepth,
    distances: [i32; 2],
    scratch: &'a mut OptflowScratch,
) -> Result<&'a [[[i32; 2]; 2]]> {
    let Some(weights) = prepare_optflow_deltas(
        preds,
        starts,
        (stride, [width, height], unit_size),
        bit_depth,
        distances,
        scratch,
    )?
    else {
        return Ok(&scratch.deltas);
    };
    let block = (preds, starts, stride, [width, height], unit_size);
    splot_core::with_simd!(backend, simd => block_deltas(simd, kernels, block, weights, &mut scratch.deltas));
    Ok(&scratch.deltas)
}

#[derive(Clone, Copy)]
struct Weights {
    distances: [i32; 2],
    downshift: u32,
    max: u16,
}

type Block<'a, P> = ([&'a [P]; 2], [usize; 2], usize, [usize; 2], usize);

type Tile<'a, P> = ([&'a [P]; 2], [usize; 2], usize);

#[inline]
fn block_deltas<S: Simd, P: ReconSample>(
    simd: S,
    kernels: KernelSelection,
    (preds, starts, stride, [width, height], unit_size): Block<'_, P>,
    weights: Weights,
    deltas: &mut [[[i32; 2]; 2]],
) {
    splot_core::in_scope!(simd, {
        let shift = unit_size.trailing_zeros();
        let columns = width >> shift;
        let mut y = 0;
        while y < height {
            let mut x = 0;
            while x < width {
                let tile_starts = starts.map(|start| start + y * stride + x);
                let tile = (preds, tile_starts, stride);
                let size = [width - x, height - y].map(|size| size.min(GRADIENT_UNIT));
                #[cfg(target_arch = "x86_64")]
                let sums = if let Some(v4) = kernels.avx512_v4()
                    && (size == [16, 16] || size == [16, 8] || size == [8, 8])
                {
                    if let (Some(p0), Some(p1)) = (P::u8_slice(preds[0]), P::u8_slice(preds[1])) {
                        crate::avx512_v4::optflow_tile_u8(
                            v4,
                            [p0, p1],
                            tile_starts,
                            stride,
                            size,
                            weights.distances,
                            weights.downshift,
                            unit_size == 4,
                        )
                    } else if let (Some(p0), Some(p1)) =
                        (P::u16_slice(preds[0]), P::u16_slice(preds[1]))
                    {
                        crate::avx512_v4::optflow_tile_u16(
                            v4,
                            [p0, p1],
                            tile_starts,
                            stride,
                            size,
                            weights.distances,
                            weights.downshift,
                            weights.max,
                            unit_size == 4,
                        )
                    } else {
                        match size {
                            [16, 16] => tile_sums::<S, P, 16, 16>(simd, tile, weights),
                            [16, _] => tile_sums::<S, P, 16, 8>(simd, tile, weights),
                            _ => tile_8x8(simd, tile, weights, unit_size == 4),
                        }
                    }
                } else {
                    match size {
                        [16, 16] => tile_sums::<S, P, 16, 16>(simd, tile, weights),
                        [16, _] => tile_sums::<S, P, 16, 8>(simd, tile, weights),
                        [_, 16] => tile_sums::<S, P, 8, 16>(simd, tile, weights),
                        _ => tile_8x8(simd, tile, weights, unit_size == 4),
                    }
                };
                #[cfg(not(target_arch = "x86_64"))]
                let sums = {
                    let _ = kernels;
                    match size {
                        [16, 16] => tile_sums::<S, P, 16, 16>(simd, tile, weights),
                        [16, _] => tile_sums::<S, P, 16, 8>(simd, tile, weights),
                        [_, 16] => tile_sums::<S, P, 8, 16>(simd, tile, weights),
                        _ => tile_8x8(simd, tile, weights, unit_size == 4),
                    }
                };
                if sums[3..] != [[0; 8]; 2] {
                    let solved = solve_units(simd, &sums, weights.distances);
                    let [tile_columns, tile_rows] = size.map(|size| size >> shift);
                    for row in 0..tile_rows {
                        let first = ((y >> shift) + row) * columns + (x >> shift);
                        for column in 0..tile_columns {
                            if let Some(delta) = deltas.get_mut(first + column) {
                                *delta = optflow_unit_delta(&solved, row * tile_columns + column);
                            }
                        }
                    }
                }
                x += GRADIENT_UNIT;
            }
            y += GRADIENT_UNIT;
        }
    });
}

const FIRST_LANE: [u8; 16] = [0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1];
const LAST_LANE: [u8; 16] = [
    14, 15, 14, 15, 14, 15, 14, 15, 14, 15, 14, 15, 14, 15, 14, 15,
];

#[expect(clippy::inline_always)]
#[inline(always)]
fn tile_sums<S: Simd, P: ReconSample, const W: usize, const H: usize>(
    simd: S,
    (preds, at, stride): Tile<'_, P>,
    weights: Weights,
) -> OptflowSums {
    let row = {
        #[inline(always)]
        |row: usize| {
            let offset = row * stride;
            let load = |pred, at| {
                let at = at + offset;
                let lanes = if W == 16 {
                    sample_row(simd, pred, at, weights.max)
                } else {
                    sample_pair(simd, pred, [at; 2], weights.max)
                };
                lanes.bitcast::<i16x16<S>>()
            };
            let first = load(preds[0], at[0]);
            let second = load(preds[1], at[1]);
            weighted_difference_row(first, second, weights.distances, weights.downshift)
        }
    };
    let (tmp0, d0) = row(0);
    let (tmp1, d1) = row(1);
    let (tmp2, d2) = row(2);
    let mut tmp = [tmp0, tmp0, tmp0, tmp1, tmp2];
    let mut diffs = [d0, d1, d2];
    let mut units = [[64; 8], [64; 8], [0; 8], [0; 8], [0; 8]];
    for half in 0..H / 8 {
        let mut sums = [i32x8::splat(simd, 0); 5];
        for line in half * 8..half * 8 + 8 {
            let [prev2, prev, current, next, next2] = tmp;
            let u = horizontal_gradient::<S, W>(current);
            let edge = (((1u32 << (H - 1)) | 1) >> line) & 1;
            let v = gradient_16([next, prev], [next2, prev2], |magnitude| {
                (magnitude + (64 >> edge)) >> (7 - edge)
            });
            accumulate_unit_sums(&mut sums, u, v, diffs[0]);
            let (incoming, incoming_diff) = if line + 3 < H {
                row(line + 3)
            } else {
                (next2, diffs[2])
            };
            tmp = [prev, current, next, next2, incoming];
            diffs = [diffs[1], diffs[2], incoming_diff];
        }
        for (sum, lanes) in sums.into_iter().enumerate() {
            let (left, right) = lanes.split();
            units[sum][half * W / 8] += left.reduce_sum();
            if W == 16 {
                units[sum][half * 2 + 1] += right.reduce_sum();
            }
        }
    }
    units
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn horizontal_gradient<S: Simd, const W: usize>(row: i16x16<S>) -> i16x16<S> {
    let simd = row.simd;
    let (left, right) = row.split();
    let repeat =
        |half: i16x8<S>, indices| half.swizzle_dyn_within_blocks(u8x16::load_array(simd, indices));
    let first = repeat(left, FIRST_LANE);
    let (before, after) = if W == 16 {
        (first.combine(left), right.combine(repeat(right, LAST_LANE)))
    } else {
        (first.combine(first), repeat(left, LAST_LANE).combine(right))
    };
    let next = row.slide_within_blocks::<1>(after);
    let next2 = row.slide_within_blocks::<2>(after);
    let prev = before.slide_within_blocks::<7>(row);
    let prev2 = before.slide_within_blocks::<6>(row);
    let edges = if W == 16 { 0x8001 } else { 0x0081 };
    gradient_16([next, prev], [next2, prev2], |magnitude| {
        edge_round(magnitude, edges)
    })
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn tile_8x8<S: Simd, P: ReconSample>(
    simd: S,
    (preds, at, stride): Tile<'_, P>,
    weights: Weights,
    quarters: bool,
) -> OptflowSums {
    let pairs: [(i16x16<S>, i16x16<S>); 4] = core::array::from_fn(|pair| {
        let [first, second] = [0, 1].map(|pred| {
            let at = at[pred] + 2 * pair * stride;
            sample_pair(simd, preds[pred], [at, at + stride], weights.max).bitcast::<i16x16<S>>()
        });
        weighted_difference_row(first, second, weights.distances, weights.downshift)
    });
    let (weighted, difference) = (pairs.map(|pair| pair.0), pairs.map(|pair| pair.1));
    if !quarters {
        return whole_8x8_of(simd, weighted, difference).map(|sum| [sum; 8]);
    }
    let halves = pair_sums(simd, weighted, difference);
    let mut units = [[16; 8], [16; 8], [0; 8], [0; 8], [0; 8]];
    for (half, sums) in halves.iter().enumerate() {
        for (units, &lanes) in units.iter_mut().zip(sums) {
            let [left, right] = column_halves(lanes);
            units[2 * half] += left;
            units[2 * half + 1] += right;
        }
    }
    units
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn sample_row<S: Simd, P: ReconSample>(simd: S, pred: &[P], at: usize, max: u16) -> u16x16<S> {
    let at = at.min(pred.len().saturating_sub(16));
    let Some(row) = pred.get(at..).and_then(<[P]>::first_chunk::<16>) else {
        return u16x16::splat(simd, 0);
    };
    if let Some(&bytes) = P::u8_slice(row).and_then(<[u8]>::first_chunk) {
        let row = u8x16::load_array(simd, bytes);
        return row.combine(row).widen().0;
    }
    let words = P::u16_slice(row).and_then(<[u16]>::first_chunk).copied();
    u16x16::load_array(simd, words.unwrap_or_default()).min(u16x16::splat(simd, max))
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn sample_pair<S: Simd, P: ReconSample>(
    simd: S,
    pred: &[P],
    at: [usize; 2],
    max: u16,
) -> u16x16<S> {
    let last = pred.len().saturating_sub(8);
    let [first, second] = at.map(|at| pred.get(at.min(last)..).and_then(<[P]>::first_chunk));
    let (Some(first), Some(second)) = (first, second) else {
        return u16x16::splat(simd, 0);
    };
    row_pair(simd, [first, second]).min(u16x16::splat(simd, max))
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn row_pair<S: Simd, P: ReconSample>(simd: S, [first, second]: [&[P; 8]; 2]) -> u16x16<S> {
    if let (Some(first), Some(second)) = (P::u8_slice(first), P::u8_slice(second)) {
        let row =
            |bytes: &[u8]| u64::from_le_bytes(bytes.first_chunk().copied().unwrap_or_default());
        let rows = u64x2::load_array(simd, [row(first), row(second)]).bitcast::<u8x16<S>>();
        return rows.combine(rows).widen().0;
    }
    let [first, second] = [first, second].map(|row| {
        let row = P::u16_slice(row).and_then(<[u16]>::first_chunk).copied();
        u16x8::load_array(simd, row.unwrap_or_default())
    });
    first.combine(second)
}

/// Writes the § 7.13.3.9 sums of an 8x8 unit, given from its first sample and stride in both references, to its lane using caller-selected `backend`, returning `false` when its SAD falls below `sad_threshold` or a sample is missing.
#[doc(hidden)]
#[expect(
    clippy::inline_always,
    reason = "a constant stride needs no row checks"
)]
#[inline(always)]
pub fn optflow_unit_8x8_with<P: ReconSample>(
    backend: SimdBackend,
    units: [(&[P], usize); 2],
    bit_depth: BitDepth,
    distances: [i32; 2],
    sad_threshold: Option<u32>,
    lane: (&mut OptflowSums, usize),
) -> bool {
    optflow_unit_8x8_with_kernels(
        backend,
        KernelSelection::default(),
        units,
        bit_depth,
        distances,
        sad_threshold,
        lane,
    )
}

/// Writes the § 7.13.3.9 sums of an 8x8 unit using `backend` and `kernels`.
#[doc(hidden)]
#[expect(
    clippy::inline_always,
    reason = "a constant stride needs no row checks"
)]
#[inline(always)]
pub fn optflow_unit_8x8_with_kernels<P: ReconSample>(
    backend: SimdBackend,
    kernels: KernelSelection,
    [first, second]: [(&[P], usize); 2],
    bit_depth: BitDepth,
    distances: [i32; 2],
    sad_threshold: Option<u32>,
    lane: (&mut OptflowSums, usize),
) -> bool {
    let threshold = sad_threshold.unwrap_or(0);
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = kernels.avx512_v4()
        && let (Some(a), Some(b)) = (P::u16_slice(first.0), P::u16_slice(second.0))
    {
        return crate::avx512_v4::optflow_unit_8x8_u16(
            v4,
            (a, first.1),
            (b, second.1),
            bit_depth,
            distances,
            threshold,
            lane.0,
            lane.1,
        );
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = kernels;
    #[cfg(target_arch = "x86_64")]
    if let (Some(a), Some(b)) = (P::u8_slice(first.0), P::u8_slice(second.0))
        && let Some(token) = backend.avx2_token()
    {
        return unit_8x8_u8_avx2(
            token,
            (a, first.1),
            (b, second.1),
            bit_depth,
            distances,
            threshold,
            lane,
        );
    }
    splot_core::with_simd!(backend, simd => {
        let (Some(first), Some(second)) = (unit_rows(simd, first), unit_rows(simd, second)) else {
            return false;
        };
        unit_8x8(simd, &[first, second], bit_depth, distances, threshold, lane)
    })
}

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    #[inline]
    fn unit_8x8_u8_avx2(
        token: Avx2,
        first: (&[u8], usize),
        second: (&[u8], usize),
        bit_depth: BitDepth,
        distances: [i32; 2],
        threshold: u32,
        out: (&mut OptflowSums, usize),
    ) -> bool {
        let (sums, lane) = out;
        use core::arch::x86_64::{
            __m256i, _mm_add_epi64, _mm_cvtsi128_si64, _mm_unpackhi_epi64, _mm256_add_epi64,
            _mm256_castsi256_si128, _mm256_cvtepu8_epi16, _mm256_extracti128_si256,
            _mm256_sad_epu8, _mm256_setr_epi64x,
        };
        use fearless_simd::SimdFrom;
        let load8x8 = |samples: &[u8], stride: usize| -> Option<[__m256i; 2]> {
            if samples.len() < 7 * stride + 8 {
                return None;
            }
            let mut r = [0i64; 8];
            for row in 0..8 {
                let slot = samples[row * stride..].first_chunk::<8>()?;
                r[row] = i64::from_le_bytes(*slot);
            }
            Some([
                _mm256_setr_epi64x(r[0], r[1], r[2], r[3]),
                _mm256_setr_epi64x(r[4], r[5], r[6], r[7]),
            ])
        };
        let (Some([a0, a1]), Some([b0, b1])) =
            (load8x8(first.0, first.1), load8x8(second.0, second.1))
        else {
            return false;
        };
        let downshift = u32::from(bit_depth.bits().saturating_sub(8));
        let sad256 = _mm256_add_epi64(_mm256_sad_epu8(a0, b0), _mm256_sad_epu8(a1, b1));
        let sad128 = _mm_add_epi64(
            _mm256_castsi256_si128(sad256),
            _mm256_extracti128_si256::<1>(sad256),
        );
        let sad =
            _mm_cvtsi128_si64(_mm_add_epi64(sad128, _mm_unpackhi_epi64(sad128, sad128))) as u32;
        if (sad >> downshift) < threshold {
            return false;
        }
        let mut unit = [0i32; 5];
        if sad != 0 && !distances.contains(&0) {
            let distances = reduce_distances(distances);
            let widen = |v: __m256i| -> [i16x16<fearless_simd::Avx2>; 2] {
                [
                    i16x16::simd_from(token, _mm256_cvtepu8_epi16(_mm256_castsi256_si128(v))),
                    i16x16::simd_from(
                        token,
                        _mm256_cvtepu8_epi16(_mm256_extracti128_si256::<1>(v)),
                    ),
                ]
            };
            let [af0, af1] = widen(a0);
            let [af2, af3] = widen(a1);
            let [bf0, bf1] = widen(b0);
            let [bf2, bf3] = widen(b1);
            let a_arr = [af0, af1, af2, af3];
            let b_arr = [bf0, bf1, bf2, bf3];
            let pairs: [(i16x16<_>, i16x16<_>); 4] = core::array::from_fn(|pair| {
                weighted_difference_row(a_arr[pair], b_arr[pair], distances, downshift)
            });
            let (weighted, difference) = (pairs.map(|pair| pair.0), pairs.map(|pair| pair.1));
            unit = whole_8x8(pair_sums(token, weighted, difference));
        }
        for (lanes, sum) in sums.iter_mut().zip(unit) {
            lanes[lane % 8] = sum;
        }
        true
    }
);

#[expect(
    clippy::inline_always,
    reason = "a constant stride needs no row checks"
)]
#[inline(always)]
fn unit_rows<S: Simd, P: ReconSample>(
    simd: S,
    (samples, stride): (&[P], usize),
) -> Option<[i16x16<S>; 4]> {
    let (mut rest, mut pairs) = (samples, [i16x16::splat(simd, 0); 4]);
    for (pair, lanes) in pairs.iter_mut().enumerate() {
        let (first, below) = rest.split_at_checked(stride)?;
        *lanes = row_pair(simd, [first.first_chunk()?, below.first_chunk()?]).bitcast();
        if pair < 3 {
            rest = below.get(stride..)?;
        }
    }
    Some(pairs)
}

#[inline(never)]
fn unit_8x8<S: Simd>(
    simd: S,
    [first, second]: &[[i16x16<S>; 4]; 2],
    bit_depth: BitDepth,
    distances: [i32; 2],
    threshold: u32,
    (sums, lane): (&mut OptflowSums, usize),
) -> bool {
    splot_core::in_scope!(simd, {
        let downshift = u32::from(bit_depth.bits().saturating_sub(8));
        let sad = unit_sad_8x8(simd, first, second);
        if u32::from(sad) >> downshift < threshold {
            return false;
        }
        let mut unit = [0; 5];
        if sad != 0 && !distances.contains(&0) {
            let distances = reduce_distances(distances);
            let pairs: [(i16x16<S>, i16x16<S>); 4] = core::array::from_fn(|pair| {
                weighted_difference_row(first[pair], second[pair], distances, downshift)
            });
            unit = whole_8x8_of(simd, pairs.map(|p| p.0), pairs.map(|p| p.1));
        }
        for (lanes, sum) in sums.iter_mut().zip(unit) {
            lanes[lane % 8] = sum;
        }
        true
    })
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn unit_sad_8x8<S: Simd>(simd: S, first: &[i16x16<S>; 4], second: &[i16x16<S>; 4]) -> u16 {
    first
        .iter()
        .zip(second)
        .fold(u16x16::splat(simd, 0), |s, (&a, &b)| {
            s + (a - b).unsigned_abs()
        })
        .reduce_sum()
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn whole_8x8_of<S: Simd>(
    simd: S,
    weighted: [i16x16<S>; 4],
    difference: [i16x16<S>; 4],
) -> [i32; 5] {
    #[cfg(target_arch = "aarch64")]
    if let Some(neon) = simd.level().as_neon() {
        return neon_sums::whole_8x8(neon, &weighted, &difference);
    }
    whole_8x8(pair_sums(simd, weighted, difference))
}

#[cfg(not(target_arch = "x86_64"))]
macro_rules! rows_grads_8x8 {
    ($w:expr) => {
        [
            row_8x8_gradients::<S, 0>($w),
            row_8x8_gradients::<S, 1>($w),
            row_8x8_gradients::<S, 2>($w),
            row_8x8_gradients::<S, 3>($w),
            row_8x8_gradients::<S, 4>($w),
            row_8x8_gradients::<S, 5>($w),
            row_8x8_gradients::<S, 6>($w),
            row_8x8_gradients::<S, 7>($w),
        ]
    };
}

#[cfg(not(target_arch = "x86_64"))]
fn split_rows<S: Simd>(simd: S, pairs: &[i16x16<S>; 4]) -> [i16x8<S>; 8] {
    let halves = pairs.map(|pair| simd.split_i16x16(pair));
    core::array::from_fn(|r| {
        if r & 1 == 0 {
            halves[r / 2].0
        } else {
            halves[r / 2].1
        }
    })
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn pair_sums<S: Simd>(
    simd: S,
    weighted: [i16x16<S>; 4],
    difference: [i16x16<S>; 4],
) -> [[i32x8<S>; 5]; 2] {
    #[cfg(target_arch = "x86_64")]
    return x86_sums::sums(simd, weighted, difference);
    #[cfg(not(target_arch = "x86_64"))]
    rows_8x8_sums(
        simd,
        &split_rows(simd, &weighted),
        &split_rows(simd, &difference),
    )
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn weighted_difference_row<S: Simd, V: SimdInt<S, Element = i16>>(
    left: V,
    right: V,
    distances: [i32; 2],
    downshift: u32,
) -> (V, V) {
    let round = |value: V| {
        if downshift == 0 {
            return value;
        }
        (value + (1 << (downshift - 1)) + (value >> 15)) >> downshift
    };
    let [near, far] = distances.map(|distance| distance as i16);
    (round(left * near - right * far), round(left - right))
}

fn reduce_distances(distances: [i32; 2]) -> [i32; 2] {
    let magnitudes = match distances[0]
        .unsigned_abs()
        .cmp(&distances[1].unsigned_abs())
    {
        core::cmp::Ordering::Equal => [1, 1],
        core::cmp::Ordering::Greater => [2, 1],
        core::cmp::Ordering::Less => [1, 2],
    };
    [
        if distances[0] < 0 {
            -magnitudes[0]
        } else {
            magnitudes[0]
        },
        if distances[1] < 0 {
            -magnitudes[1]
        } else {
            magnitudes[1]
        },
    ]
}

macro_rules! gradient_lanes {
    ($ty:ty, $near:expr, $far:expr, $round:expr) => {{
        let near = ($near[0] - $near[1]) * 42;
        let far = ($far[0] - $far[1]) * 5;
        let magnitude: $ty = ($round)((near.max(far) - near.min(far)).bitcast()).bitcast();
        let sign = far.simd_gt(near).to_vector();
        (magnitude ^ sign) - sign
    }};
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn gradient_16<S: Simd>(
    near: [i16x16<S>; 2],
    far: [i16x16<S>; 2],
    round: impl FnOnce(u16x16<S>) -> u16x16<S>,
) -> i16x16<S> {
    gradient_lanes!(i16x16<S>, near, far, round)
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn edge_round<S: Simd>(magnitude: u16x16<S>, edges: u64) -> u16x16<S> {
    mask16x16::from_bitmask(magnitude.simd, edges)
        .select((magnitude + 32) >> 6, (magnitude + 64) >> 7)
}

/// Solves § 7.13.3.9 for eight units: row and column per reference, one lane per unit.
#[doc(hidden)]
pub fn solve_optflow_units_with(
    backend: SimdBackend,
    sums: &OptflowSums,
    distances: [i32; 2],
) -> [[[i32; 8]; 2]; 2] {
    splot_core::with_simd!(backend, simd => solve_units(simd, sums, reduce_distances(distances)))
}

/// The row and column per reference of the unit in `lane`.
#[doc(hidden)]
#[inline]
#[must_use]
pub fn optflow_unit_delta(solved: &[[[i32; 8]; 2]; 2], lane: usize) -> [[i32; 2]; 2] {
    core::array::from_fn(|list| core::array::from_fn(|axis| solved[list][axis][lane % 8]))
}

/// The reduced product is below 2^24, so the split right shifts of 31 or more in § 7.13.3.12 also round to zero.
#[inline(never)]
fn solve_units<S: Simd>(simd: S, sums: &OptflowSums, distances: [i32; 2]) -> [[[i32; 8]; 2]; 2] {
    splot_core::in_scope!(simd, {
        let splat = |value| i32x8::splat(simd, value);
        let (zero, one) = (splat(0), splat(1));
        let signed = |magnitude: i32x8<S>, sign: i32x8<S>| (magnitude ^ sign) - sign;
        let load = |lanes| i32x8::load_array_ref(simd, lanes);
        let raw = sums.each_ref().map(load);
        let [su2, sv2, suv, suw, svw] = raw.map(|lanes| msb(lanes.abs()));
        let product = (su2 + sv2.max(svw)).max(suw + sv2.max(suv)).max(suv + svw);
        let reduction = (product - (MAX_LS_BITS as i32 - 5)).max(zero) >> 1;
        let bias = (one << reduction) >> 1;
        let [su2, sv2, suv, suw, svw] =
            raw.map(|lanes| signed((lanes.abs() + bias) >> reduction, lanes >> 31));
        let determinant = su2 * sv2 - suv * suv;
        let live = determinant.simd_gt(zero).to_vector();
        let unit = determinant.simd_eq(one).to_vector();
        let determinant = determinant.max(one);
        let top = msb(determinant);
        let fraction = (determinant << (splat(31) - top)) & i32::MAX;
        let index = ((fraction + (1 << 23)).bitcast::<u32x8<S>>() >> 24).bitcast::<i32x8<S>>();
        let inverse = reciprocal(index);
        let inverse_msb = ((inverse >> 9) + 8) & !unit;
        let divide = |value: i32x8<S>| {
            let magnitude = value.abs();
            let reduction = (msb(magnitude) + inverse_msb - (MAX_LS_BITS as i32 - 4)).max(zero);
            let reduced = (magnitude + ((one << reduction) >> 1)) >> reduction;
            let shift = top + (10 - MV_REFINE_PREC_BITS as i32) - reduction;
            let left = (-shift).max(zero).bitcast::<u32x8<S>>();
            let right = shift.max(zero).min(31).bitcast::<u32x8<S>>();
            let scaled = (reduced * inverse).bitcast::<u32x8<S>>() << left;
            let half = (u32x8::splat(simd, 1) << right) >> 1;
            signed(((scaled + half) >> right).bitcast(), value >> 31) & live
        };
        let (col, row) = (divide(suv * svw - sv2 * suw), divide(suv * suw - su2 * svw));
        distances.map(|distance| {
            [row, col].map(|value| {
                let delta = value * distance;
                delta.clamp(-MV_DELTA_LIMIT, MV_DELTA_LIMIT).to_array()
            })
        })
    })
}

/// The § 7.13.3.22 `Div_Lut` entries at `index`.
#[expect(clippy::inline_always)]
#[inline(always)]
fn reciprocal<S: Simd>(index: i32x8<S>) -> i32x8<S> {
    let divisor = (index + 128).to_float::<f32x8<S>>();
    (f32x8::splat(index.simd, 65_536.0) / divisor + 0.5).to_int()
}

/// `ilog2(value | 1)`; clearing the bit eight below the top keeps the `f32` conversion from rounding up.
#[expect(clippy::inline_always)]
#[inline(always)]
fn msb<S: Simd>(value: i32x8<S>) -> i32x8<S> {
    let float = (value & !(value >> 8)).to_float::<f32x8<S>>();
    (float.bitcast::<i32x8<S>>() >> 23).max(127) - 127
}

#[cfg(not(target_arch = "x86_64"))]
#[allow(clippy::inline_always)]
#[inline(always)]
fn rows_8x8_sums<S: Simd>(
    simd: S,
    weighted: &[i16x8<S>; 8],
    difference: &[i16x8<S>; 8],
) -> [[i32x8<S>; 5]; 2] {
    let gradients = rows_grads_8x8!(weighted);
    let mut halves = [[i32x8::splat(simd, 0); 5]; 2];
    let accumulate =
        |sums: &mut [i32x8<S>; 5], rows: &[(i16x8<S>, i16x8<S>)], difference: &[i16x8<S>]| {
            for (&(u, v), &w) in rows.iter().zip(difference) {
                for (sum, (left, right)) in
                    sums.iter_mut()
                        .zip([(u, u), (v, v), (u, v), (u, w), (v, w)])
                {
                    let (low, high) = left.widening_mul(right);
                    *sum += low.combine(high);
                }
            }
        };
    let (top, bottom) = gradients.split_at(4);
    accumulate(&mut halves[0], top, &difference[..4]);
    accumulate(&mut halves[1], bottom, &difference[4..]);
    halves
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn whole_8x8<S: Simd>([top, bottom]: [[i32x8<S>; 5]; 2]) -> [i32; 5] {
    splot_core::simd::lanes_from_fn(
        #[inline(always)]
        |sum| (top[sum] + bottom[sum]).reduce_sum() + i32::from(sum < 2) * 64,
    )
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn accumulate_unit_sums<S: Simd>(
    sums: &mut [i32x8<S>; 5],
    u: i16x16<S>,
    v: i16x16<S>,
    w: i16x16<S>,
) {
    for (sum, (left, right)) in sums
        .iter_mut()
        .zip([(u, u), (v, v), (u, v), (u, w), (v, w)])
    {
        #[cfg(target_arch = "x86_64")]
        {
            *sum += left.pairwise_dot_product(right);
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let products = [left.split(), right.split()];
            let half = |first: i16x8<S>, second: i16x8<S>| {
                let (low, high) = first.widening_mul(second);
                low + high
            };
            *sum += half(products[0].0, products[1].0).combine(half(products[0].1, products[1].1));
        }
    }
}

#[cfg(target_arch = "aarch64")]
mod neon_sums {
    use super::{row_8x8_gradients, split_rows};
    use core::arch::aarch64::*;
    use fearless_simd::{Neon, Simd, SimdBase, i16x8, i16x16};

    macro_rules! mac {
        ($s:expr, $a:expr, $b:expr) => {{
            let (s, a, b) = ($s, $a, $b);
            vmlal_high_s16(vmlal_s16(s, vget_low_s16(a), vget_low_s16(b)), a, b)
        }};
    }

    #[inline]
    pub(super) fn whole_8x8<S: Simd>(t: Neon, w: &[i16x16<S>; 4], d: &[i16x16<S>; 4]) -> [i32; 5] {
        let simd = w[0].simd;
        let (w, d) = (split_rows(simd, w), split_rows(simd, d));
        let g = rows_grads_8x8!(&w);
        whole_8x8_kernel(
            t,
            g.map(|(u, v)| [u.to_array(), v.to_array()]),
            d.map(SimdBase::to_array),
        )
    }

    fearless_simd::kernel! {
        #[inline(always)]
        fn whole_8x8_kernel(t: Neon, gradients: [[[i16; 8]; 2]; 8], difference: [[i16; 8]; 8]) -> [i32; 5] {
            let mut acc = [vdupq_n_s32(0); 5];
            for (&[u, v], &w) in gradients.iter().zip(&difference) {
                let (u, v, w): (int16x8_t, int16x8_t, int16x8_t) = (
                    i16x8::load_array(t, u).into(), i16x8::load_array(t, v).into(), i16x8::load_array(t, w).into(),
                );
                for (sum, (l, r)) in acc.iter_mut().zip([(u, u), (v, v), (u, v), (u, w), (v, w)]) { *sum = mac!(*sum, l, r); }
            }
            [vaddvq_s32(acc[0]) + 64, vaddvq_s32(acc[1]) + 64, vaddvq_s32(acc[2]), vaddvq_s32(acc[3]), vaddvq_s32(acc[4])]
        }
    }
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn column_halves<S: Simd>(lanes: i32x8<S>) -> [i32; 2] {
    let (first, second) = lanes.split();
    #[cfg(target_arch = "x86_64")]
    {
        let [a, b, c, d] = *(first + second);
        [a + b, c + d]
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        [first.reduce_sum(), second.reduce_sum()]
    }
}

#[cfg(not(target_arch = "x86_64"))]
#[allow(clippy::inline_always)]
#[inline(always)]
fn clamped_neighbours<S: Simd, V: SimdBase<S>, const LAST: usize>(
    samples: V,
    first: V,
    last: V,
) -> [V; 4] {
    debug_assert_eq!(LAST + 1, V::LEN);
    let next = samples.slide::<1>(last);
    let prev = first.slide::<LAST>(samples);
    [next, prev, next.slide::<1>(last), first.slide::<LAST>(prev)]
}

#[cfg(not(target_arch = "x86_64"))]
#[allow(clippy::inline_always)]
#[inline(always)]
fn row_8x8_gradients<S: Simd, const ROW: usize>(rows: &[i16x8<S>; 8]) -> (i16x8<S>, i16x8<S>) {
    let reversed = rows[ROW].reverse();
    let [next, prev, next2, prev2] = clamped_neighbours::<S, _, 7>(rows[ROW], reversed, reversed);
    let u = gradient_i16([next, prev], [next2, prev2], |magnitude| {
        let edge = fearless_simd::mask16x8::from_bitmask(magnitude.simd, 0b1000_0001);
        edge.select((magnitude + 32) >> 6, (magnitude + 64) >> 7)
    });
    let shift = if ROW == 0 || ROW == 7 { 6 } else { 7 };
    let v = gradient_i16(
        [rows[(ROW + 1).min(7)], rows[ROW.saturating_sub(1)]],
        [rows[(ROW + 2).min(7)], rows[ROW.saturating_sub(2)]],
        |magnitude| (magnitude + (1 << (shift - 1))) >> shift,
    );
    (u, v)
}

#[cfg(not(target_arch = "x86_64"))]
#[allow(clippy::inline_always)]
#[inline(always)]
fn gradient_i16<S: Simd>(
    near: [i16x8<S>; 2],
    far: [i16x8<S>; 2],
    round: impl FnOnce(u16x8<S>) -> u16x8<S>,
) -> i16x8<S> {
    gradient_lanes!(i16x8<S>, near, far, round)
}

#[cfg(test)]
#[path = "../tests/support/optflow_oracle.rs"]
mod oracle;

#[cfg(test)]
mod tests {
    use super::*;

    fn derive8(p0: &[u16], p1: &[u16], bd: BitDepth, dist: [i32; 2]) -> [[i32; 2]; 2] {
        let mut sc = OptflowScratch::default();
        derive_optflow_mv_deltas_into_with(
            crate::test_backend(),
            [p0, p1],
            [0; 2],
            8,
            [8, 8],
            8,
            bd,
            dist,
            &mut sc,
        )
        .unwrap()[0]
    }

    #[test]
    fn optical_flow_precision_fused_units_8x8_and_validation() {
        let b = crate::test_backend();
        let rnd = |s: usize, i: usize| {
            ((i.wrapping_add(s) as u32).wrapping_mul(2_654_435_761) >> 16) as u16
        };
        let mut cases = Vec::new();
        for xx in [64, 4096, 65536] {
            for yy in [64, 4096, 8192] {
                for xy in [0, xx.min(yy) - 1, 1 - xx.min(yy)] {
                    cases.extend([0, 4095, -4096, 8193].map(|xd| [xx, yy, xy, xd, -xd]));
                }
            }
        }
        for den in (0..22).flat_map(|exp| [1 << exp, (1 << exp) | 3, (2 << exp) - 1]) {
            for half in 0..34 {
                let val = den * half / 16;
                cases.extend([val, -val, val + 1].map(|val| [den, 1, 0, val, val & 3]));
            }
            cases.push([den, 1, 0, (1 << 24) - 1, 0]);
        }
        for i in 0..4096 {
            let limit = 1 << (i % 11);
            let at = |k: usize| i32::from(rnd(3, 16 * i + k)) % (2 * limit) - limit;
            let dot = |(a, b): (usize, usize)| {
                (0..4).map(|k| 16 * at(a + k) * at(b + k)).sum::<i32>() + i32::from(a == b)
            };
            cases.push([(0, 0), (4, 4), (0, 4), (0, 8), (4, 8)].map(dot));
        }
        for (index, cases) in cases.chunks(8).enumerate() {
            let dist = [[1, -2], [2, 1], [-1, 1]][index % 3];
            let sums = [0, 1, 2, 3, 4]
                .map(|sum| core::array::from_fn(|lane| cases[lane % cases.len()][sum]));
            let solved = solve_optflow_units_with(b, &sums, dist);
            for (lane, case) in cases.iter().enumerate() {
                let want = oracle::displacement(case.map(i64::from), dist.map(i64::from));
                assert_eq!(optflow_unit_delta(&solved, lane), want, "{case:?} {dist:?}");
            }
        }
        baseline_simd!(simd => for index in 0..129 {
            let (_, scale) = crate::intra_dc_math::resolve_divisor(256 + 2 * index - index / 128).unwrap();
            assert_eq!(reciprocal(i32x8::splat(simd, index as i32)).to_array(), [i32::from(scale); 8]);
        });

        let fill = |kind: usize, i: usize, w: usize, max: u16| match kind {
            0 => 0,
            1 => max,
            2 => max * u16::from(i & 1 != 0),
            3 => max * u16::from((i / w + i % w) & 1 == 0),
            4 => rnd(1, i) % (max + 1),
            _ => rnd(7, i) % (max + 64),
        };
        #[cfg_attr(not(target_arch = "x86_64"), allow(unused_mut))]
        let mut selections = vec![KernelSelection::default()];
        #[cfg(target_arch = "x86_64")]
        if let Some(_v4) = crate::wide_kernels::test_support::native_avx512() {
            let resolved = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Avx512)
                .expect("avx512 host");
            selections.push(KernelSelection::of(resolved));
        }
        let mut sc = OptflowScratch::default();
        for bd in [BitDepth::Eight, BitDepth::Ten] {
            let max = bd.max_sample();
            for (sw, sh, n) in [
                (8, 8, 4),
                (8, 8, 8),
                (8, 16, 8),
                (16, 8, 8),
                (16, 16, 8),
                (24, 8, 8),
                (32, 16, 8),
            ] {
                let sz = [sw, sh];
                for (f0, f1) in [(0, 1), (2, 3), (4, 5), (0, 0), (1, 1)] {
                    for dist in [[1, -1], [2, -1], [-1, 2], [0, 2]] {
                        for (st, starts) in
                            [(sw, [0, 0]), (sw + 8, [2 * (sw + 8) + 3, 4 * (sw + 8) + 1])]
                        {
                            let len = starts[1] + (sh - 1) * st + sw;
                            let ws = [f0, f1]
                                .map(|f| (0..len).map(|i| fill(f, i, st, max)).collect::<Vec<_>>());
                            let want =
                                oracle::spec_deltas([&ws[0], &ws[1]], starts, st, sz, n, bd, dist);
                            let ps = [&ws[0][..], &ws[1][..]];
                            for &kernels in &selections {
                                let got = derive_optflow_mv_deltas_into_with_kernels(
                                    b, kernels, ps, starts, st, sz, n, bd, dist, &mut sc,
                                );
                                assert_eq!(got.unwrap(), &want[..]);
                                if bd == BitDepth::Eight {
                                    let bs = ws.each_ref().map(|p| {
                                        p.iter().map(|&s| s.min(255) as u8).collect::<Vec<_>>()
                                    });
                                    let ps = [&bs[0][..], &bs[1][..]];
                                    let got = derive_optflow_mv_deltas_into_with_kernels(
                                        b, kernels, ps, starts, st, sz, n, bd, dist, &mut sc,
                                    );
                                    assert_eq!(got.unwrap(), &want[..]);
                                }
                            }
                        }
                    }
                }
            }
            let sh = u32::from(bd.bits() - 8);
            for (f0, f1) in [(0, 1), (2, 4), (4, 3)] {
                let [a, bb] = [f0, f1].map(|f| {
                    (0..64)
                        .map(|i| fill(f, i, 8, max) & max)
                        .collect::<Vec<_>>()
                });
                let sad: u32 = a
                    .iter()
                    .zip(&bb)
                    .map(|(&x, &y)| u32::from(x.abs_diff(y)))
                    .sum();
                for dist in [[1, -1], [3, 2], [0, 2]] {
                    let delta = derive8(&a, &bb, bd, dist);
                    for thr in [None, Some(sad >> sh), Some((sad >> sh) + 1)] {
                        let want = thr.is_none_or(|t| (sad >> sh) >= t).then_some(delta);
                        for &kernels in &selections {
                            let mut sums = [[7; 8]; 5];
                            let lane = (&mut sums, 3);
                            let solve = if bd == BitDepth::Eight {
                                let bytes = [&a, &bb]
                                    .map(|p| p.iter().map(|&v| v as u8).collect::<Vec<_>>());
                                let units = bytes.each_ref().map(|p| (&p[..], 8));
                                optflow_unit_8x8_with_kernels(
                                    b, kernels, units, bd, dist, thr, lane,
                                )
                            } else {
                                let units = [(&a[..], 8), (&bb[..], 8)];
                                optflow_unit_8x8_with_kernels(
                                    b, kernels, units, bd, dist, thr, lane,
                                )
                            };
                            let solved = solve_optflow_units_with(b, &sums, dist);
                            assert_eq!(solve.then(|| optflow_unit_delta(&solved, 3)), want);
                        }
                    }
                }
            }
        }

        let (left, right) = (
            [0, 1023, 1, 512, 1023, 7, 0, 333],
            [1023, 0, 2, 511, 1023, 9, 0, 1000],
        );
        for dist in [[1, 1], [2, -1], [-1, 2]] {
            for ds in [0, 2] {
                let (wt, df) = baseline_simd!(simd => {
                    let (w, d) = weighted_difference_row(i16x8::load_array(simd, left), i16x8::load_array(simd, right), dist, ds);
                    (w.to_array(), d.to_array())
                });
                for l in 0..8 {
                    let (lhs, rhs) = (i32::from(left[l]), i32::from(right[l]));
                    assert_eq!(
                        wt[l],
                        round2_signed_i32(dist[0] * lhs - dist[1] * rhs, ds) as i16
                    );
                    assert_eq!(df[l], round2_signed_i32(lhs - rhs, ds) as i16);
                }
            }
        }
        let ramp: Vec<u16> = (0..64).map(|i| 100 + (i % 8) as u16).collect();
        let d8 = derive8(&ramp, &[100; 64], BitDepth::Eight, [1, -1]);
        assert_eq!(d8, [[0, -14], [0, 14]]);
        let ramp10: Vec<u16> = ramp.iter().map(|s| s * 4).collect();
        assert_eq!(derive8(&ramp10, &[400; 64], BitDepth::Ten, [1, -1]), d8);
        let p = [80u16; 256];
        for (p0, st, sz, u) in [
            (&p[..63], 8, [8, 8], 8),
            (&p[..], 4, [8, 8], 8),
            (&p[..], 16, [16, 16], 4),
            (&p[..], 16, [12, 8], 8),
            (&p[..], 16, [8, 8], 2),
        ] {
            let res = derive_optflow_mv_deltas_into_with(
                b,
                [p0, &p[..]],
                [0; 2],
                st,
                sz,
                u,
                BitDepth::Eight,
                [1, -1],
                &mut sc,
            );
            assert!(res.is_err() && sc.deltas.is_empty());
        }
    }
}
