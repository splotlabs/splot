// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use fearless_simd::{i16x8, i16x16, i32x8, mask16x16, prelude::*, u8x16, u16x8, u16x16, u64x2};
use splot_core::simd::SimdBackend;

use crate::intra_dc_math::resolve_divisor_32;
use crate::math::round2_signed_i32;
use crate::{BitDepth, ReconError, ReconSample, Result};

#[cfg(target_arch = "x86_64")]
mod x86_sums;
#[cfg(target_arch = "x86_64")]
use x86_sums::{rows_8x8_sums, unit_8x8};

const GRADIENT_UNIT: usize = 16;
const MAX_LS_BITS: u32 = 26;
const MV_REFINE_PREC_BITS: i32 = 4;
const MV_DELTA_LIMIT: i32 = 1 << MV_REFINE_PREC_BITS;

/// Reusable working storage for optical-flow motion-vector derivation.
#[derive(Debug, Default)]
pub struct OptflowScratch {
    deltas: Vec<[[i32; 2]; 2]>,
}

#[cfg(feature = "test-oracle")]
/// Returns the complete displacement state written to the fixture scratch.
pub fn optflow_scratch_deltas(scratch: &OptflowScratch) -> &[[[i32; 2]; 2]] {
    &scratch.deltas
}

#[cfg(test)]
pub(crate) fn derive_optflow_mv_deltas(
    pred0: &[u16],
    pred1: &[u16],
    width: usize,
    height: usize,
    unit_size: usize,
    bit_depth: BitDepth,
    distances: [i32; 2],
) -> Result<Vec<[[i32; 2]; 2]>> {
    let mut scratch = OptflowScratch::default();
    derive_optflow_mv_deltas_into(
        [pred0, pred1],
        [0; 2],
        width,
        [width, height],
        unit_size,
        bit_depth,
        distances,
        &mut scratch,
    )?;
    Ok(core::mem::take(&mut scratch.deltas))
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
        return Err(ReconError::ZeroDimension {
            field: if width == 0 {
                "optical-flow predictor width"
            } else {
                "optical-flow predictor height"
            },
        });
    }
    if !width.is_multiple_of(8)
        || !height.is_multiple_of(8)
        || !(unit_size == 8 || unit_size == 4 && width == 8 && height == 8)
    {
        return Err(ReconError::InvalidParameter {
            context: "InvalidOptflowUnitSize",
        });
    }
    if stride < width {
        return Err(ReconError::BufferLengthMismatch {
            expected: width,
            actual: stride,
        });
    }
    let overflow = || ReconError::ArithmeticOverflow {
        context: "optical-flow predictor span",
    };
    let span = (height - 1)
        .checked_mul(stride)
        .and_then(|rows| rows.checked_add(width))
        .ok_or_else(overflow)?;
    for (pred, start) in preds.iter().zip(starts) {
        let end = start.checked_add(span).ok_or_else(overflow)?;
        if pred.len() < end {
            return Err(ReconError::BufferLengthMismatch {
                expected: end,
                actual: pred.len(),
            });
        }
    }
    scratch
        .deltas
        .resize((width / unit_size) * (height / unit_size), [[0; 2]; 2]);
    if distances.contains(&0) {
        return Ok(None);
    }
    let mut weights = Weights {
        distances: reduce_distances(distances),
        downshift: u32::from(bit_depth.bits().saturating_sub(8)),
        max: bit_depth.max_sample(),
    };
    if P::u8_slice(&[]).is_some() {
        weights.downshift = 0;
    }
    Ok(Some(weights))
}

#[cfg(test)]
#[expect(clippy::too_many_arguments)]
pub(crate) fn derive_optflow_mv_deltas_into<'a, P: ReconSample>(
    preds: [&[P]; 2],
    starts: [usize; 2],
    stride: usize,
    [width, height]: [usize; 2],
    unit_size: usize,
    bit_depth: BitDepth,
    distances: [i32; 2],
    scratch: &'a mut OptflowScratch,
) -> Result<&'a [[[i32; 2]; 2]]> {
    derive_optflow_mv_deltas_into_with(
        crate::test_backend(),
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

/// Derives AV2 § 7.13.3.9 optical-flow deltas for each `unit_size` square using `backend`.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
#[expect(clippy::too_many_arguments)]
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
    strided_deltas_observed(
        backend,
        (preds, starts, stride, [width, height], unit_size),
        bit_depth,
        distances,
        scratch,
        &mut |_| {},
    )
}

#[cfg(feature = "test-oracle")]
/// Returns the tile arithmetic paths selected for the fixture.
///
/// # Errors
/// Returns an error on invalid fixture geometry or displacement arithmetic.
#[expect(clippy::too_many_arguments)]
pub fn optflow_strided_fixture_paths<P: ReconSample>(
    backend: SimdBackend,
    preds: [&[P]; 2],
    starts: [usize; 2],
    stride: usize,
    shape: [usize; 2],
    unit: usize,
    depth: BitDepth,
    distances: [i32; 2],
) -> Result<String> {
    let mut routes = Vec::new();
    strided_deltas_observed(
        backend,
        (preds, starts, stride, shape, unit),
        depth,
        distances,
        &mut OptflowScratch::default(),
        &mut |route| routes.push(route),
    )?;
    routes.dedup();
    Ok(routes.join("+"))
}

#[inline]
fn strided_deltas_observed<'a, P: ReconSample>(
    backend: SimdBackend,
    block: Block<'_, P>,
    bit_depth: BitDepth,
    distances: [i32; 2],
    scratch: &'a mut OptflowScratch,
    observe: &mut impl FnMut(&'static str),
) -> Result<&'a [[[i32; 2]; 2]]> {
    let (preds, starts, stride, shape, unit_size) = block;
    let Some(weights) = prepare_optflow_deltas(
        preds,
        starts,
        (stride, shape, unit_size),
        bit_depth,
        distances,
        scratch,
    )?
    else {
        observe("optflow.strided.zero-distance");
        return Ok(&scratch.deltas);
    };
    if let Err(error) = splot_core::with_simd!(backend, simd => block_deltas(simd, block, weights, &mut scratch.deltas, observe))
    {
        scratch.deltas.clear();
        return Err(error);
    }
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
    (preds, starts, stride, [width, height], unit_size): Block<'_, P>,
    weights: Weights,
    deltas: &mut [[[i32; 2]; 2]],
    observe: &mut impl FnMut(&'static str),
) -> Result<()> {
    splot_core::in_scope!(simd, {
        let shift = unit_size.trailing_zeros();
        let columns = width >> shift;
        let mut y = 0;
        while y < height {
            let mut x = 0;
            while x < width {
                let tile = (preds, starts.map(|start| start + y * stride + x), stride);
                let size = [width - x, height - y].map(|size| size.min(GRADIENT_UNIT));
                let sums = match size {
                    [16, 16] => {
                        observe(if cfg!(target_arch = "x86_64") {
                            "optflow.strided.tile16x16.x86-paired-sums"
                        } else {
                            "optflow.strided.tile16x16.fearless-sums"
                        });
                        tile_sums::<S, P, 16, 16>(simd, tile, weights)
                    }
                    [16, _] => {
                        observe(if cfg!(target_arch = "x86_64") {
                            "optflow.strided.tile16x8.x86-paired-sums"
                        } else {
                            "optflow.strided.tile16x8.fearless-sums"
                        });
                        tile_sums::<S, P, 16, 8>(simd, tile, weights)
                    }
                    [_, 16] => {
                        observe(if cfg!(target_arch = "x86_64") {
                            "optflow.strided.tile8x16.x86-paired-sums"
                        } else {
                            "optflow.strided.tile8x16.fearless-sums"
                        });
                        tile_sums::<S, P, 8, 16>(simd, tile, weights)
                    }
                    _ => {
                        observe(if cfg!(target_arch = "x86_64") {
                            "optflow.strided.tile8x8.x86-paired-sums"
                        } else {
                            "optflow.strided.tile8x8.fearless-sums"
                        });
                        tile_8x8(simd, tile, weights, unit_size == 4)
                    }
                };
                let [tile_columns, tile_rows] = size.map(|size| size >> shift);
                for row in 0..tile_rows {
                    let first = ((y >> shift) + row) * columns + (x >> shift);
                    for column in 0..tile_columns {
                        let sums = sums[row * tile_columns + column];
                        if let Some(delta) = deltas.get_mut(first + column)
                            && sums[3..] != [0; 2]
                        {
                            *delta = solve_sums(sums, weights.distances)?;
                        }
                    }
                }
                x += GRADIENT_UNIT;
            }
            y += GRADIENT_UNIT;
        }
        Ok(())
    })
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
) -> [[i32; 5]; 4] {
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
    let mut units = [[0; 5]; 4];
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
            units[half * W / 8][sum] = left.reduce_sum();
            if W == 16 {
                units[half * 2 + 1][sum] = right.reduce_sum();
            }
        }
    }
    units.map(|sums| unit_sums(sums, 64))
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
) -> [[i32; 5]; 4] {
    let pairs: [(i16x16<S>, i16x16<S>); 4] = core::array::from_fn(|pair| {
        let [first, second] = [0, 1].map(|pred| {
            let at = at[pred] + 2 * pair * stride;
            sample_pair(simd, preds[pred], [at, at + stride], weights.max).bitcast::<i16x16<S>>()
        });
        weighted_difference_row(first, second, weights.distances, weights.downshift)
    });
    let rows = |pairs: [i16x16<S>; 4]| -> [i16x8<S>; 8] {
        let halves = pairs.map(SimdSplit::split);
        core::array::from_fn(|row| {
            let (low, high) = halves[row / 2];
            if row % 2 == 0 { low } else { high }
        })
    };
    let (weighted, difference) = (pairs.map(|pair| pair.0), pairs.map(|pair| pair.1));
    let halves = rows_8x8_sums(simd, &rows(weighted), &rows(difference));
    if !quarters {
        return [whole_8x8(halves), [0; 5], [0; 5], [0; 5]];
    }
    let mut units = [[0; 5]; 4];
    for (half, sums) in halves.iter().enumerate() {
        for (sum, &lanes) in sums.iter().enumerate() {
            [units[2 * half][sum], units[2 * half + 1][sum]] = column_halves(lanes);
        }
    }
    units.map(|sums| unit_sums(sums, 16))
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
    let rows = at.map(|at| {
        let row = pred.get(at.min(last)..).and_then(<[P]>::first_chunk::<8>);
        row.map_or(&[][..], |row| &row[..])
    });
    if let [Some(first), Some(second)] = rows.map(P::u8_slice) {
        let row =
            |bytes: &[u8]| u64::from_le_bytes(bytes.first_chunk().copied().unwrap_or_default());
        let rows = u64x2::load_array(simd, [row(first), row(second)]).bitcast::<u8x16<S>>();
        return rows.combine(rows).widen().0;
    }
    let [first, second] = rows.map(|row| {
        let row = P::u16_slice(row).and_then(<[u16]>::first_chunk).copied();
        u16x8::load_array(simd, row.unwrap_or_default())
    });
    first.combine(second).min(u16x16::splat(simd, max))
}

/// Derives the § 7.13.3.9 optical-flow delta for an 8x8 eight-bit unit using caller-selected `backend`, returning `Ok(None)` when its SAD falls below `sad_threshold`.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
#[doc(hidden)]
#[inline]
pub fn optflow_unit_8x8_u8_with(
    backend: SimdBackend,
    rows: [[u64; 8]; 2],
    distances: [i32; 2],
    sad_threshold: Option<u32>,
) -> Result<Option<[[i32; 2]; 2]>> {
    packed_byte_observed(backend, rows, distances, sad_threshold, &mut |_| {})
}

#[inline]
fn packed_byte_observed(
    backend: SimdBackend,
    rows: [[u64; 8]; 2],
    distances: [i32; 2],
    sad_threshold: Option<u32>,
    observe: &mut impl FnMut(&'static str),
) -> Result<Option<[[i32; 2]; 2]>> {
    let reduced = if distances.contains(&0) {
        [0; 2]
    } else {
        reduce_distances(distances)
    };
    splot_core::with_simd!(backend, simd => unit_8x8(simd, &rows, reduced, sad_threshold.unwrap_or(0), observe))
}

#[cfg(not(target_arch = "x86_64"))]
#[inline]
fn unit_8x8<S: Simd>(
    simd: S,
    rows: &[[u64; 8]; 2],
    distances: [i32; 2],
    sad_threshold: u32,
    observe: &mut impl FnMut(&'static str),
) -> Result<Option<[[i32; 2]; 2]>> {
    let widen = |rows: &[u64; 8]| -> [i16x8<S>; 8] {
        let mut lanes = [i16x8::splat(simd, 0); 8];
        for (pair, lanes) in rows
            .as_chunks::<2>()
            .0
            .iter()
            .zip(lanes.as_chunks_mut::<2>().0)
        {
            let (low, high) =
                simd.widen_u8x16(fearless_simd::u64x2::load_array_ref(simd, pair).bitcast());
            *lanes = [low.bitcast(), high.bitcast()];
        }
        lanes
    };
    let (first, second) = (widen(&rows[0]), widen(&rows[1]));
    let difference: [i16x8<S>; 8] = core::array::from_fn(|row| first[row] - second[row]);
    let sad = difference
        .iter()
        .fold(i16x8::splat(simd, 0), |sum, row| sum + row.abs());
    observe("optflow.packed-byte.fearless-sad");
    if u32::from(sad.reduce_sum().unsigned_abs()) < sad_threshold {
        return Ok(None);
    }
    if distances == [0; 2] {
        return Ok(Some([[0; 2]; 2]));
    }
    let [near, far] = distances.map(|distance| distance as i16);
    let weighted = core::array::from_fn(|row| first[row] * near - second[row] * far);
    observe("optflow.packed-byte.fearless-solve");
    solve_sums(
        whole_8x8(rows_8x8_sums(simd, &weighted, &difference)),
        distances,
    )
    .map(Some)
}

/// Derives the § 7.13.3.9 optical-flow delta for an 8x8 `u16` unit using caller-selected `backend`, returning `Ok(None)` when its SAD falls below `sad_threshold`.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
#[doc(hidden)]
#[inline]
pub fn optflow_unit_8x8_u16_with(
    backend: SimdBackend,
    rows: [[[u16; 8]; 8]; 2],
    bit_depth: BitDepth,
    distances: [i32; 2],
    sad_threshold: Option<u32>,
) -> Result<Option<[[i32; 2]; 2]>> {
    packed_word_observed(
        backend,
        rows,
        bit_depth,
        distances,
        sad_threshold,
        &mut |_| {},
    )
}

#[inline]
fn packed_word_observed(
    backend: SimdBackend,
    rows: [[[u16; 8]; 8]; 2],
    bit_depth: BitDepth,
    distances: [i32; 2],
    sad_threshold: Option<u32>,
    observe: &mut impl FnMut(&'static str),
) -> Result<Option<[[i32; 2]; 2]>> {
    let threshold = sad_threshold.unwrap_or(0);
    let downshift = u32::from(bit_depth.bits().saturating_sub(8));
    let max = bit_depth.max_sample();
    splot_core::with_simd!(backend, simd => {
        unit_8x8_u16_simd(simd, &rows, downshift, max, distances, threshold, observe)
    })
}

#[inline]
fn unit_8x8_u16_simd<S: Simd>(
    simd: S,
    rows: &[[[u16; 8]; 8]; 2],
    downshift: u32,
    max: u16,
    distances: [i32; 2],
    threshold: u32,
    observe: &mut impl FnMut(&'static str),
) -> Result<Option<[[i32; 2]; 2]>> {
    let load = |rows: &[[u16; 8]; 8]| -> [u16x16<S>; 4] {
        let pairs = rows.as_flattened().as_chunks::<16>().0;
        core::array::from_fn(|pair| {
            pairs.get(pair).map_or(u16x16::splat(simd, 0), |pair| {
                u16x16::load_array_ref(simd, pair).min(u16x16::splat(simd, max))
            })
        })
    };
    let (first, second) = (load(&rows[0]), load(&rows[1]));
    let sad = first
        .iter()
        .zip(&second)
        .fold(u16x16::splat(simd, 0), |sum, (&a, &b)| {
            sum + (a.cast_signed() - b.cast_signed()).unsigned_abs()
        })
        .reduce_sum();
    observe("optflow.packed-word.fearless-sad");
    if u32::from(sad) >> downshift < threshold {
        return Ok(None);
    }
    if distances.contains(&0) {
        return Ok(Some([[0; 2]; 2]));
    }
    let distances = reduce_distances(distances);
    let pairs: [(i16x16<_>, i16x16<_>); 4] = core::array::from_fn(|pair| {
        weighted_difference_row(
            first[pair].bitcast(),
            second[pair].bitcast(),
            distances,
            downshift,
        )
    });
    let (weighted, difference) = (pairs.map(|pair| pair.0), pairs.map(|pair| pair.1));
    if unchanged(simd, &difference) {
        return Ok(Some([[0; 2]; 2]));
    }
    observe(if cfg!(target_arch = "x86_64") {
        "optflow.packed-word.x86-paired-solve"
    } else {
        "optflow.packed-word.fearless-solve"
    });
    solve_sums(whole_8x8(pair_sums(simd, weighted, difference)), distances).map(Some)
}

#[cfg(feature = "test-oracle")]
/// Returns the SAD and solve paths executed by a packed optical-flow fixture.
///
/// # Errors
/// Returns an error if displacement arithmetic fails.
pub fn optflow_packed_fixture_paths(
    backend: SimdBackend,
    rows: [[[u16; 8]; 8]; 2],
    bit_depth: BitDepth,
    distances: [i32; 2],
    threshold: Option<u32>,
) -> Result<String> {
    let mut routes = Vec::new();
    let mut observe = |route| routes.push(route);
    if bit_depth == BitDepth::Eight {
        let bytes = rows.map(|rows| rows.map(|row| u64::from_le_bytes(row.map(|x| x as u8))));
        packed_byte_observed(backend, bytes, distances, threshold, &mut observe)?;
    } else {
        packed_word_observed(backend, rows, bit_depth, distances, threshold, &mut observe)?;
    }
    Ok(routes.join("+"))
}

#[inline]
fn unchanged<S: Simd>(simd: S, difference: &[i16x16<S>; 4]) -> bool {
    difference
        .iter()
        .fold(u16x16::splat(simd, 0), |changed, pair| {
            changed | pair.bitcast::<u16x16<S>>()
        })
        .reduce_max()
        == 0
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
    {
        let rows = |pairs: [i16x16<S>; 4]| -> [i16x8<S>; 8] {
            let halves = pairs.map(|pair| simd.split_i16x16(pair));
            core::array::from_fn(|row| {
                if row % 2 == 0 {
                    halves[row / 2].0
                } else {
                    halves[row / 2].1
                }
            })
        };
        rows_8x8_sums(simd, &rows(weighted), &rows(difference))
    }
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

fn solve_sums(sums: [i32; 5], distances: [i32; 2]) -> Result<[[i32; 2]; 2]> {
    let [mut su2, mut sv2, mut suv, mut suw, mut svw] = sums;
    let (b_su2, b_sv2, b_suv, b_suw, b_svw) = (
        1 + msb(su2 as u32),
        1 + msb(sv2 as u32),
        1 + msb(suv.unsigned_abs()),
        1 + msb(suw.unsigned_abs()),
        1 + msb(svw.unsigned_abs()),
    );
    let max_product_bits = (b_su2 + b_sv2)
        .max(b_sv2 + b_suw)
        .max(b_suv + b_svw)
        .max(b_su2 + b_svw)
        .max(b_suv + b_suw);
    let reduction = max_product_bits.saturating_sub(MAX_LS_BITS - 3) >> 1;
    if reduction != 0 {
        let bias = 1 << (reduction - 1);
        [su2, sv2, suv, suw, svw] = sums.map(|v| (v + (v >> 31) + bias) >> reduction);
    }
    let determinant = su2 * sv2 - suv * suv;
    if determinant <= 0 {
        return Ok([[0; 2]; 2]);
    }
    let [col_neg, row_neg] = divide_and_round(
        [sv2 * suw - suv * svw, su2 * svw - suv * suw],
        determinant,
        MV_REFINE_PREC_BITS - 1,
    )?;
    let (row, col) = (-row_neg, -col_neg);
    Ok(distances.map(|d| {
        [
            (row * d).clamp(-MV_DELTA_LIMIT, MV_DELTA_LIMIT),
            (col * d).clamp(-MV_DELTA_LIMIT, MV_DELTA_LIMIT),
        ]
    }))
}

#[cfg(not(target_arch = "x86_64"))]
#[allow(clippy::inline_always)]
#[inline(always)]
fn rows_8x8_sums<S: Simd>(
    simd: S,
    weighted: &[i16x8<S>; 8],
    difference: &[i16x8<S>; 8],
) -> [[i32x8<S>; 5]; 2] {
    let gradients = [
        row_8x8_gradients::<S, 0>(weighted),
        row_8x8_gradients::<S, 1>(weighted),
        row_8x8_gradients::<S, 2>(weighted),
        row_8x8_gradients::<S, 3>(weighted),
        row_8x8_gradients::<S, 4>(weighted),
        row_8x8_gradients::<S, 5>(weighted),
        row_8x8_gradients::<S, 6>(weighted),
        row_8x8_gradients::<S, 7>(weighted),
    ];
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
    let sums = splot_core::simd::lanes_from_fn(
        #[inline(always)]
        |sum| (top[sum] + bottom[sum]).reduce_sum(),
    );
    unit_sums(sums, 64)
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

fn unit_sums(raw: [i32; 5], area: i32) -> [i32; 5] {
    [raw[0] + area, raw[1] + area, raw[2], raw[3], raw[4]]
}

fn divide_and_round(values: [i32; 2], denominator: i32, shift: i32) -> Result<[i32; 2]> {
    let (denominator_shift, inverse) = if denominator == 1 {
        (0i32, 1i32)
    } else {
        let (denominator_shift, inverse) = resolve_divisor_32(denominator as u32)?;
        (i32::from(denominator_shift), i32::from(inverse))
    };
    let inverse_msb = msb(inverse as u32);
    let mut result = [0i32; 2];
    for (output, value) in result.iter_mut().zip(values) {
        if value == 0 {
            continue;
        }
        let sign = value.signum();
        let mut magnitude = value.abs();
        let reduction = (msb(magnitude as u32) + inverse_msb + 4).saturating_sub(MAX_LS_BITS);
        magnitude = round2_signed_i32(magnitude, reduction);
        let increase = shift + reduction as i32 - denominator_shift;
        magnitude = if increase <= -31 {
            let reduced = round2_signed_i32(magnitude, (-increase - 30) as u32);
            round2_signed_i32(reduced * inverse, 30)
        } else if increase >= 0 {
            magnitude * inverse * (1i32 << increase)
        } else {
            round2_signed_i32(magnitude * inverse, (-increase) as u32)
        };
        *output = sign * magnitude;
    }
    Ok(result)
}

fn msb(value: u32) -> u32 {
    u32::BITS - 1 - value.max(1).leading_zeros()
}

#[cfg(any(test, feature = "test-oracle"))]
pub(crate) mod tests {

    use super::*;

    /// § 7.13.3.9 to § 7.13.3.12 per sample, as the specification writes
    /// them: the deltas of every `n` x `n` unit of a `w` x `h` block whose
    /// predictions start at `starts` with rows `stride` apart.
    ///
    /// # Errors
    /// Returns an error on invalid displacement arithmetic.
    pub fn spec_deltas(
        preds: [&[u16]; 2],
        starts: [usize; 2],
        stride: usize,
        [width, height]: [usize; 2],
        n: usize,
        bit_depth: BitDepth,
        distances: [i32; 2],
    ) -> Result<Vec<[[i32; 2]; 2]>> {
        if distances.contains(&0) {
            return Ok(vec![[[0; 2]; 2]; (width / n) * (height / n)]);
        }
        let dist = reduce_distances(distances);
        let shift = u32::from(bit_depth.bits() - 8);
        let max = i32::from(bit_depth.max_sample());
        let clip1 = |pred: usize, i: usize, j: usize| {
            i32::from(preds[pred][starts[pred] + i * stride + j]).min(max)
        };
        let tmp =
            |i, j| round2_signed_i32(dist[0] * clip1(0, i, j) - dist[1] * clip1(1, i, j), shift);
        let p_diff = |i, j| round2_signed_i32(clip1(0, i, j) - clip1(1, i, j), shift);
        let gradient = |i: usize, j: usize, vertical: bool| {
            let (at, len) = if vertical { (i, height) } else { (j, width) };
            let start = (at >> 4) << 4;
            let end = (start + GRADIENT_UNIT).min(len) - 1;
            let tap = |k: usize| if vertical { tmp(k, j) } else { tmp(i, k) };
            let prev = at.saturating_sub(1).max(start);
            let prev2 = at.saturating_sub(2).max(start);
            let mut temp = 42 * (tap((at + 1).min(end)) - tap(prev))
                - 5 * (tap((at + 2).min(end)) - tap(prev2));
            if at + 1 > end || at < start + 1 {
                temp <<= 1;
            }
            round2_signed_i32(temp, 7)
        };
        let mut deltas = Vec::new();
        for i_base in (0..height).step_by(n) {
            for j_base in (0..width).step_by(n) {
                let mut sums = [0; 5];
                for i in i_base..i_base + n {
                    for j in j_base..j_base + n {
                        let (u, v) = (gradient(i, j, false), gradient(i, j, true));
                        let diff = p_diff(i, j);
                        for (sum, product) in
                            sums.iter_mut()
                                .zip([u * u, v * v, u * v, u * diff, v * diff])
                        {
                            *sum += product;
                        }
                    }
                }
                deltas.push(solve_sums(unit_sums(sums, (n * n) as i32), dist)?);
            }
        }
        Ok(deltas)
    }

    /// The fused kernel matches the per-sample oracle for every block shape
    /// of the non-TIP path (gradient units 8 or 16 wide and high, blocks
    /// wider and higher than one unit), from byte and word predictions with
    /// a window stride and packed, at 8 and 10 bits, on random, all-max,
    /// 0 / max alternating, flat and out-of-range samples.
    #[test]
    fn fused_units_match_the_spec_oracle() {
        let shapes = [
            (8, 8, 4),
            (8, 8, 8),
            (8, 16, 8),
            (16, 8, 8),
            (16, 16, 8),
            (8, 32, 8),
            (32, 8, 8),
            (16, 32, 8),
            (32, 16, 8),
            (32, 32, 8),
            (64, 16, 8),
            (24, 8, 8),
            (8, 24, 8),
        ];
        let random = |seed: usize| {
            move |i: usize| ((i.wrapping_add(seed) as u32).wrapping_mul(2_654_435_761) >> 16) as u16
        };
        for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
            let max = bit_depth.max_sample();
            let fills: [&dyn Fn(usize, usize) -> u16; 8] = [
                &|i, _| random(1)(i) % (max + 1),
                &|i, _| random(7)(i) % (max + 1),
                &|_, _| max,
                &|i, w| if (i / w + i % w) % 2 == 0 { max } else { 0 },
                &|i, _| if i % 2 == 0 { 0 } else { max },
                &|i, w| if (i / w) % 2 == 0 { max } else { 0 },
                &|_, _| 90,
                &|i, _| random(3)(i) % (max + 64),
            ];
            for (shape_w, shape_h, n) in shapes {
                for (first, second) in [
                    (0, 1),
                    (2, 3),
                    (3, 4),
                    (4, 3),
                    (5, 2),
                    (6, 6),
                    (7, 0),
                    (1, 5),
                ] {
                    for distances in [[1, -1], [2, -1], [-1, 2], [3, 1], [-4, -2], [1, 1], [0, 2]] {
                        for (stride, starts) in [
                            (shape_w, [0, 0]),
                            (shape_w + 8, [2 * (shape_w + 8) + 3, 4 * (shape_w + 8) + 1]),
                        ] {
                            let len = starts[1] + (shape_h - 1) * stride + shape_w;
                            let plane = |fill: &dyn Fn(usize, usize) -> u16| -> Vec<u16> {
                                (0..len).map(|i| fill(i, stride)).collect()
                            };
                            let words = [plane(fills[first]), plane(fills[second])];
                            let want = spec_deltas(
                                [&words[0], &words[1]],
                                starts,
                                stride,
                                [shape_w, shape_h],
                                n,
                                bit_depth,
                                distances,
                            )
                            .unwrap();
                            let mut scratch = OptflowScratch::default();
                            let context = format!(
                                "{bit_depth:?} {shape_w}x{shape_h}/{n} {first}/{second} {distances:?} {stride}"
                            );
                            let got = derive_optflow_mv_deltas_into(
                                [&words[0][..], &words[1][..]],
                                starts,
                                stride,
                                [shape_w, shape_h],
                                n,
                                bit_depth,
                                distances,
                                &mut scratch,
                            );
                            assert_eq!(got.unwrap(), &want[..], "u16 {context}");
                            if bit_depth != BitDepth::Eight {
                                continue;
                            }
                            let bytes = words.each_ref().map(|plane| {
                                plane
                                    .iter()
                                    .map(|&sample| sample.min(255) as u8)
                                    .collect::<Vec<u8>>()
                            });
                            let got = derive_optflow_mv_deltas_into(
                                [&bytes[0][..], &bytes[1][..]],
                                starts,
                                stride,
                                [shape_w, shape_h],
                                n,
                                bit_depth,
                                distances,
                                &mut scratch,
                            );
                            assert_eq!(got.unwrap(), &want[..], "u8 {context}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn unit_8x8_u8_and_u16_match_strided_derivation() {
        let fills: [fn(usize, u16) -> u16; 6] = [
            |i, m| ((i * 73 + i / 13 * 29 + (i * i) % 7) as u16) & m,
            |i, m| if (i + i / 13) % 3 == 0 { m } else { 0 },
            |i, m| ((i * 7919) as u16) & m,
            |i, m| (i as u16 & 1) + (m >> 1),
            |_, _| 0,
            |_, m| m,
        ];
        for (bit_depth, shift) in [(BitDepth::Eight, 0u32), (BitDepth::Ten, 2)] {
            let max = bit_depth.max_sample();
            for distances in [[1, -1], [3, 2], [-4, 1], [0, 2]] {
                for (first, second) in [(0, 1), (1, 2), (2, 0), (3, 3), (4, 5), (5, 4)] {
                    let a: Vec<u16> = (0..64).map(|i| fills[first](i, max)).collect();
                    let b: Vec<u16> = (0..64).map(|i| fills[second](i + 5, max)).collect();
                    let sad: u32 = a
                        .iter()
                        .zip(&b)
                        .map(|(&x, &y)| u32::from(x.abs_diff(y)))
                        .sum();
                    let delta =
                        derive_optflow_mv_deltas(&a, &b, 8, 8, 8, bit_depth, distances).unwrap()[0];
                    for threshold in [None, Some(sad >> shift), Some((sad >> shift) + 1)] {
                        let want = threshold
                            .is_none_or(|t| (sad >> shift) >= t)
                            .then_some(delta);
                        let got = if bit_depth == BitDepth::Eight {
                            let rows = [&a, &b].map(|p| {
                                core::array::from_fn(|r| {
                                    u64::from_le_bytes(core::array::from_fn(|c| p[r * 8 + c] as u8))
                                })
                            });
                            optflow_unit_8x8_u8_with(
                                crate::test_backend(),
                                rows,
                                distances,
                                threshold,
                            )
                            .unwrap()
                        } else {
                            let rows = [&a, &b].map(|p| {
                                core::array::from_fn(|r| core::array::from_fn(|c| p[r * 8 + c]))
                            });
                            optflow_unit_8x8_u16_with(
                                crate::test_backend(),
                                rows,
                                bit_depth,
                                distances,
                                threshold,
                            )
                            .unwrap()
                        };
                        assert_eq!(
                            got, want,
                            "{bit_depth:?} {distances:?} {first}/{second} {threshold:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn optflow_weighted_diff_invariants_and_validation() {
        let (left, right) = (
            [0, 1023, 1, 512, 1023, 7, 0, 333],
            [1023, 0, 2, 511, 1023, 9, 0, 1000],
        );
        for distances in [[1, 1], [2, -1], [-1, 2], [-2, -1], [1, -2]] {
            for downshift in [0, 2] {
                let (w, d) = baseline_simd!(simd => {
                    let (w, d) = weighted_difference_row(i16x8::load_array(simd, left), i16x8::load_array(simd, right), distances, downshift);
                    (w.to_array(), d.to_array())
                });
                for l in 0..8 {
                    let (a, b) = (i32::from(left[l]), i32::from(right[l]));
                    assert_eq!(
                        (w[l], d[l]),
                        (
                            round2_signed_i32(distances[0] * a - distances[1] * b, downshift)
                                as i16,
                            round2_signed_i32(a - b, downshift) as i16
                        )
                    );
                }
            }
        }
        let flat = [80u16; 64];
        let mut scratch = OptflowScratch::default();
        assert_eq!(
            derive_optflow_mv_deltas(&flat, &flat, 8, 8, 8, BitDepth::Eight, [3, -3]).unwrap(),
            vec![[[0; 2]; 2]]
        );
        assert_eq!(
            derive_optflow_mv_deltas_into(
                [&flat[..]; 2],
                [0; 2],
                8,
                [8, 8],
                4,
                BitDepth::Eight,
                [1, -2],
                &mut scratch
            )
            .unwrap()
            .len(),
            4
        );
        let ptr = scratch.deltas.as_ptr();
        assert_eq!(
            derive_optflow_mv_deltas_into(
                [&flat[..]; 2],
                [0; 2],
                8,
                [8, 8],
                4,
                BitDepth::Eight,
                [1, -2],
                &mut scratch
            )
            .unwrap()
            .len(),
            4
        );
        assert_eq!(scratch.deltas.as_ptr(), ptr);
        let (ramp, base): (Vec<u16>, Vec<u16>) = (
            (0..64).map(|i| 100 + (i % 8) as u16).collect(),
            vec![100u16; 64],
        );
        let d8 = derive_optflow_mv_deltas(&ramp, &base, 8, 8, 8, BitDepth::Eight, [1, -1]).unwrap();
        assert_eq!(d8, vec![[[0, -14], [0, 14]]]);
        let (r10, b10): (Vec<u16>, Vec<u16>) = (
            ramp.iter().map(|s| s * 4).collect(),
            base.iter().map(|s| s * 4).collect(),
        );
        assert_eq!(
            derive_optflow_mv_deltas(&r10, &b10, 8, 8, 8, BitDepth::Ten, [1, -1]).unwrap(),
            d8
        );
        let hi: Vec<u16> = (0..64).map(|i| if i & 1 == 0 { 1023 } else { 0 }).collect();
        let lo: Vec<u16> = hi.iter().map(|&v| 1023 - v).collect();
        assert!(
            derive_optflow_mv_deltas(&hi, &lo, 8, 8, 8, BitDepth::Ten, [2, -1]).unwrap()[0]
                .iter()
                .flatten()
                .all(|&v| v.abs() <= 16)
        );
        assert_eq!(
            derive_optflow_mv_deltas(&[0; 64], &[255; 64], 8, 8, 8, BitDepth::Eight, [0, -1])
                .unwrap(),
            vec![[[0; 2]; 2]]
        );
        let p = [80u16; 256];
        for (pred0, stride, size, unit) in [
            (&p[..63], 8, [8, 8], 8),
            (&p[..], 4, [8, 8], 8),
            (&p[..], 16, [16, 16], 4),
            (&p[..], 16, [12, 8], 8),
            (&p[..], 16, [8, 8], 2),
        ] {
            assert!(
                derive_optflow_mv_deltas_into(
                    [pred0, &p[..]],
                    [0; 2],
                    stride,
                    size,
                    unit,
                    BitDepth::Eight,
                    [1, -1],
                    &mut scratch
                )
                .is_err()
            );
            assert!(scratch.deltas.is_empty());
        }
    }
}
