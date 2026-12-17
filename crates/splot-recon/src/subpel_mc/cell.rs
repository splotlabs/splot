// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Fused § 7.13.3.18 prediction of 4x4 and 8x8 compound cells.

use super::block::{self, Window};
use super::{CellPlacement, InterpolationFilter};
use crate::PlaneSlice;
use crate::format::ReconSample;
use fearless_simd::{Simd, prelude::*, u8x16, u16x8, u32x4, u64x2};
use splot_core::simd::SimdBackend;

#[cfg(test)]
#[inline]
#[expect(clippy::too_many_arguments)]
pub(super) fn compound_at<P: block::Sample>(
    backend: SimdBackend,
    references: [&PlaneSlice<'_, P>; 2],
    interp: InterpolationFilter,
    size: usize,
    placements: [CellPlacement; 2],
    clip: (i32, u16),
    output: &mut [P],
    stride: usize,
) -> bool {
    (size == 4 || size == 8)
        && block::compound(
            backend,
            references,
            placements.map(|(start, _)| Window::new(interp, size, size, start)),
            placements.map(|(_, bounds)| bounds),
            clip,
            output,
            stride,
        )
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn fullpel_cell<S: Simd, const N: usize>(
    simd: S,
    sources: [(&[u8], usize); 2],
    origins: [usize; 2],
    forward: i32,
    output: &mut [u8],
    stride: usize,
) {
    let load_rows = |(samples, step): (&[u8], usize), origin: usize, row: usize| -> u8x16<S> {
        let at = |lane: usize| origin + (row + lane) * step;
        if N == 8 {
            let word = |at: usize| {
                samples
                    .get(at..)
                    .and_then(<[u8]>::first_chunk::<8>)
                    .map_or(0, |b| u64::from_le_bytes(*b))
            };
            u64x2::from_slice(simd, &[word(at(0)), word(at(1))]).bitcast()
        } else {
            let lanes: [u32; 4] = core::array::from_fn(|lane| {
                samples
                    .get(at(lane)..)
                    .and_then(<[u8]>::first_chunk::<4>)
                    .map_or(0, |b| u32::from_le_bytes(*b))
            });
            u32x4::from_slice(simd, &lanes).bitcast()
        }
    };
    for row in (0..N).step_by(16 / N) {
        let (a, b) = (
            load_rows(sources[0], origins[0], row),
            load_rows(sources[1], origins[1], row),
        );
        let (low, high) = if forward == 8 {
            let (low, high) = simd.widening_add_u8x16(a, b);
            ((low + 1) >> 1, (high + 1) >> 1)
        } else {
            let (a0, a1) = simd.widening_mul_u8x16(a, u8x16::splat(simd, forward as u8));
            let (b0, b1) = simd.widening_mul_u8x16(b, u8x16::splat(simd, (16 - forward) as u8));
            ((a0 + b0 + 8) >> 4, (a1 + b1 + 8) >> 4)
        };
        let bytes = simd.narrow_u16x8(low, high);
        if N == 8 {
            let words = bytes.bitcast::<u64x2<S>>();
            for lane in 0..2 {
                if let Some(slot) = output
                    .get_mut((row + lane) * stride..)
                    .and_then(<[u8]>::first_chunk_mut::<8>)
                {
                    *slot = words[lane].to_le_bytes();
                }
            }
        } else {
            let words = bytes.bitcast::<u32x4<S>>();
            for lane in 0..4 {
                if let Some(slot) = output
                    .get_mut((row + lane) * stride..)
                    .and_then(<[u8]>::first_chunk_mut::<4>)
                {
                    *slot = words[lane].to_le_bytes();
                }
            }
        }
    }
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn fullpel_cell_u16<S: Simd, const N: usize>(
    simd: S,
    sources: [(&[u16], usize); 2],
    origins: [usize; 2],
    (forward, max): (i32, u16),
    output: &mut [u16],
    stride: usize,
) {
    let rows = |(samples, step): (&[u16], usize), origin: usize, row: usize| -> u16x8<S> {
        let at = |lane: usize| origin + (row + lane) * step;
        if N == 8 {
            return samples
                .get(at(0)..)
                .and_then(<[u16]>::first_chunk::<8>)
                .map_or(u16x8::splat(simd, 0), |lanes| {
                    u16x8::load_array_ref(simd, lanes)
                });
        }
        let word = |lane: usize| {
            samples
                .get(at(lane)..)
                .and_then(<[u16]>::first_chunk::<4>)
                .map_or(0, |lanes| {
                    lanes
                        .iter()
                        .rev()
                        .fold(0, |word, &lane| word << 16 | u64::from(lane))
                })
        };
        u64x2::from_slice(simd, &[word(0), word(1)]).bitcast()
    };
    let max = u16x8::splat(simd, max);
    for row in (0..N).step_by(8 / N) {
        let (a, b) = (
            rows(sources[0], origins[0], row),
            rows(sources[1], origins[1], row),
        );
        let weighted = || {
            #[cfg(target_arch = "x86_64")]
            if let Some(t) = simd.level().as_avx2() {
                use core::arch::x86_64::*;
                use fearless_simd::SimdInto;
                fearless_simd::kernel!(
                    /// Bias unsigned words into the signed domain. Both weights together restore 16 times the bias.
                    #[inline]
                    fn weighted_words(_t: Avx2, a: __m128i, b: __m128i, w: i32) -> __m128i {
                        let pair =
                            _mm256_set_m128i(_mm_unpackhi_epi16(a, b), _mm_unpacklo_epi16(a, b));
                        let signed = _mm256_xor_si256(pair, _mm256_set1_epi16(i16::MIN));
                        let weights = _mm256_set1_epi32(w | ((16 - w) << 16));
                        let products = _mm256_madd_epi16(signed, weights);
                        let rounded = _mm256_add_epi32(products, _mm256_set1_epi32((1 << 19) + 8));
                        let y = _mm256_srli_epi32::<4>(rounded);
                        _mm_packus_epi32(
                            _mm256_castsi256_si128(y),
                            _mm256_extracti128_si256::<1>(y),
                        )
                    }
                );
                return weighted_words(t, a.into(), b.into(), forward).simd_into(simd);
            }
            let (a0, a1) = simd.widening_mul_u16x8(a, u16x8::splat(simd, forward as u16));
            let (b0, b1) = simd.widening_mul_u16x8(b, u16x8::splat(simd, (16 - forward) as u16));
            simd.narrow_u32x4((a0 + b0 + 8) >> 4, (a1 + b1 + 8) >> 4)
        };
        let average = if forward == 8 {
            (a + b + 1) >> 1
        } else {
            weighted()
        }
        .min(max);
        if N == 8 {
            if let Some(slot) = output
                .get_mut(row * stride..)
                .and_then(<[u16]>::first_chunk_mut::<8>)
            {
                average.store_array(slot);
            }
            continue;
        }
        let lanes = average.to_array();
        for lane in 0..2 {
            if let Some(slot) = output
                .get_mut((row + lane) * stride..)
                .and_then(<[u16]>::first_chunk_mut::<4>)
            {
                *slot = core::array::from_fn(|column| lanes[4 * lane + column]);
            }
        }
    }
}

pub(super) fn fullpel_u8(
    backend: SimdBackend,
    sources: [(&[u8], usize); 2],
    origins: [usize; 2],
    size: usize,
    forward: i32,
    output: &mut [u8],
    stride: usize,
) -> bool {
    let 0..=16 = forward else { return false };
    splot_core::with_simd!(backend, simd => match (size, forward) {
        (4, 8) => fullpel_cell::<_, 4>(simd, sources, origins, 8, output, stride),
        (4, _) => fullpel_cell::<_, 4>(simd, sources, origins, forward, output, stride),
        (_, 8) => fullpel_cell::<_, 8>(simd, sources, origins, 8, output, stride),
        _ => fullpel_cell::<_, 8>(simd, sources, origins, forward, output, stride),
    });
    true
}

pub(super) fn fullpel_u16(
    backend: SimdBackend,
    sources: [(&[u16], usize); 2],
    origins: [usize; 2],
    size: usize,
    clip: (i32, u16),
    output: &mut [u16],
    stride: usize,
) -> bool {
    let 0..=16 = clip.0 else { return false };
    splot_core::with_simd!(backend, simd => {
        fullpel_u16_simd(simd, sources, origins, size, clip, output, stride);
    });
    true
}

#[inline]
pub(super) fn fullpel_u16_simd<S: Simd>(
    simd: S,
    sources: [(&[u16], usize); 2],
    origins: [usize; 2],
    size: usize,
    clip: (i32, u16),
    output: &mut [u16],
    stride: usize,
) {
    splot_core::in_scope!(simd, {
        match (size, clip.0) {
            (4, 8) => fullpel_cell_u16::<_, 4>(simd, sources, origins, (8, clip.1), output, stride),
            (4, _) => fullpel_cell_u16::<_, 4>(simd, sources, origins, clip, output, stride),
            (_, 8) => fullpel_cell_u16::<_, 8>(simd, sources, origins, (8, clip.1), output, stride),
            _ => fullpel_cell_u16::<_, 8>(simd, sources, origins, clip, output, stride),
        }
    });
}

const PROGRAM_CELLS: usize = 256;

/// A program of unscaled compound cells of one grid plane that share a size and filter: each cell's `row, col` output position and both references' `CellPlacement`.
#[derive(Clone, Default)]
pub struct CompoundCells(Vec<Cell>);

impl CompoundCells {
    /// Appends a cell at output `row, col`, or returns `false` without storing it when the program is full.
    #[inline]
    pub fn push(&mut self, [row, col]: [usize; 2], placements: [CellPlacement; 2]) -> bool {
        let free = self.0.len() < PROGRAM_CELLS;
        let (Ok(row), Ok(col), true) = (u32::try_from(row), u32::try_from(col), free) else {
            return false;
        };
        self.0.push(([row, col], placements));
        true
    }

    /// The number of cells.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the program holds no cell.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether `written` marks every cell.
    #[must_use]
    #[inline]
    pub fn all_in(&self, written: &[u64; PROGRAM_CELLS / 64]) -> bool {
        written.iter().map(|bits| bits.count_ones()).sum::<u32>() as usize == self.0.len()
    }

    /// Removes every cell.
    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// The output position and placements of cell `index`.
    #[must_use]
    #[inline]
    pub fn get(&self, index: usize) -> Option<([usize; 2], [CellPlacement; 2])> {
        let ([row, col], placements) = *self.0.get(index)?;
        Some(([row as usize, col as usize], placements))
    }
}

type CellPlane<'a, 'b, T, O> = ([&'a PlaneSlice<'b, T>; 2], &'a mut [O], usize);
pub(super) type Plane<'a, 'b, P> = CellPlane<'a, 'b, P, P>;
pub(super) type Written = [[u64; PROGRAM_CELLS / 64]; 2];

/// The output `row, col` and placements of a cell.
pub(super) type Cell = ([u32; 2], [CellPlacement; 2]);

/// The filter and size of the cells of a program, and the plane size of § 7.13.3.22 implicit masks.
pub(super) type Shape = (usize, usize, Option<(usize, usize)>);

/// Whether the plane of size `frame` covers the `width, height` cells of both references at their 1/1024-sample `starts`.
#[doc(hidden)]
#[must_use]
#[inline]
pub fn cells_inside(
    starts: [[i32; 2]; 2],
    [width, height]: [usize; 2],
    frame: (usize, usize),
) -> bool {
    let outside = starts.map(|[x, y]| {
        let (x, y) = (x >> 10, y >> 10);
        x | y | (frame.0 as i32 - width as i32 - x) | (frame.1 as i32 - height as i32 - y)
    });
    outside[0] | outside[1] >= 0
}

/// The [`covered_alone`] samples of a `size`-square cell, none without the plane size `frame` of implicit masks.
#[inline]
pub(super) fn alone(
    placements: &[CellPlacement; 2],
    size: usize,
    frame: Option<(usize, usize)>,
) -> [u64; 2] {
    let starts = placements.map(|(start, _)| start);
    frame
        .filter(|&frame| !cells_inside(starts, [size; 2], frame))
        .map_or([0; 2], |frame| covered_alone(starts, size, frame))
}

/// The samples of a `size`-square cell that only the first and only the second reference covers, one bit each in row order.
#[inline(never)]
fn covered_alone(starts: [[i32; 2]; 2], size: usize, frame: (usize, usize)) -> [u64; 2] {
    let columns = u64::MAX / ((1 << size) - 1);
    let [first, second] = starts.map(|start| {
        let span = |axis: usize, edge: usize, unit: usize| {
            let below = |edge: i32| {
                let lanes = (edge - (start[axis] >> 10)).clamp(0, size as i32) as usize;
                ((1u128 << (lanes * unit)) - 1) as u64
            };
            below(edge as i32) & !below(0)
        };
        (span(0, frame.0, 1) * columns) & span(1, frame.1, size)
    });
    [first & !second, second & !first]
}

/// Gives both `predictors` of a cell the samples that only one reference covers, by its [`covered_alone`] bits.
#[expect(clippy::inline_always)]
#[inline(always)]
pub(super) fn cover<S: Simd, V, R: Copy, const G: usize>(
    simd: S,
    predictors: [[R; G]; 2],
    alone: [u64; 2],
) -> [[R; G]; 2]
where
    V: SimdBase<S> + SimdFrom<R, S> + Into<R>,
    V::Mask: Select<V>,
{
    let [mut first, mut second] = predictors;
    if alone != [0; 2] {
        for (group, (a, b)) in first.iter_mut().zip(&mut second).enumerate() {
            let [one, two] =
                alone.map(|bits| V::Mask::from_bitmask(simd, bits >> (group * V::LEN)));
            let (x, y) = (V::simd_from(simd, *a), V::simd_from(simd, *b));
            (*a, *b) = (two.select(y, x).into(), one.select(x, y).into());
        }
    }
    [first, second]
}

/// Runs a `CompoundCells` program of `size`-square cells into each plane using `backend`. With the plane size `frame` of § 7.13.3.22 implicit masks, a sample that only one reference covers takes that reference alone.
#[doc(hidden)]
#[inline]
pub fn subpel_compound_cells_with<T: ReconSample, O: ReconSample>(
    backend: SimdBackend,
    mut planes: [Option<CellPlane<'_, '_, T, O>>; 2],
    interp: InterpolationFilter,
    (size, frame): (usize, Option<(usize, usize)>),
    cells: &mut CompoundCells,
    (cwp_weight, bit_depth): (i16, crate::format::BitDepth),
) -> Written {
    if size != 4 && size != 8 {
        return [[0; PROGRAM_CELLS / 64]; 2];
    }
    let clip = (i32::from(cwp_weight), bit_depth.max_sample());
    let shape = (usize::from(interp.pass_index(size as u32)), size, frame);
    macro_rules! run_depth {
        ($kernel:path, $as_view:ident, $as_out:ident) => {{
            let planes = planes.each_mut().map(|plane| {
                let ([first, second], output, stride) = plane.as_mut()?;
                let views = [first.$as_view()?, second.$as_view()?];
                (*stride >= size).then_some((views, O::$as_out(output)?, *stride))
            });
            by_geometry(planes, |planes| {
                program($kernel, backend, planes, &shape, cells, clip)
            })
        }};
    }
    if O::u8_slice(&[]).is_some() {
        run_depth!(super::eight_bit::program, as_u8, u8_slice_mut)
    } else {
        run_depth!(super::sixteen_bit::program, as_u16, u16_slice_mut)
    }
}

fn by_geometry<P: block::Sample>(
    planes: [Option<Plane<'_, '_, P>>; 2],
    mut run: impl FnMut([Option<Plane<'_, '_, P>>; 2]) -> Written,
) -> Written {
    let shared = match &planes {
        [Some((first, ..)), Some((second, ..))] => {
            first
                .iter()
                .zip(second.iter())
                .flat_map(|(a, b)| a.geometry().into_iter().zip(b.geometry()))
                .fold(0, |diff, (a, b)| diff | (a ^ b))
                == 0
        }
        [None, Some(_)] => false,
        [_, None] => true,
    };
    if shared {
        return run(planes);
    }
    let [first, second] = planes;
    [run([first, None])[0], run([second, None])[0]]
}

#[inline(never)]
fn program<P: block::Sample>(
    kernel: impl Fn(
        SimdBackend,
        &mut [Option<Plane<'_, '_, P>>; 2],
        &Shape,
        &[Cell],
        (i32, u16),
    ) -> Written,
    backend: SimdBackend,
    mut planes: [Option<Plane<'_, '_, P>>; 2],
    shape: &Shape,
    cells: &CompoundCells,
    clip: (i32, u16),
) -> Written {
    let written = kernel(backend, &mut planes, shape, &cells.0, clip);
    if cells.all_in(&written[0]) {
        return written;
    }
    cell_by_cell(backend, &mut planes, *shape, &cells.0, clip, written)
}

fn cell_by_cell<P: block::Sample>(
    backend: SimdBackend,
    planes: &mut [Option<Plane<'_, '_, P>>; 2],
    (filter, size, frame): Shape,
    cells: &[Cell],
    clip: (i32, u16),
    mut written: Written,
) -> Written {
    for (index, &([row, col], placements)) in cells.iter().enumerate() {
        if written[0][index / 64 % 4] & 1 << (index % 64) != 0
            || alone(&placements, size, frame) != [0; 2]
        {
            continue;
        }
        let windows =
            placements.map(|(start, _)| Window::of_filters([filter; 2], size, size, start));
        let bounds = placements.map(|(_, bounds)| bounds);
        for (slot, written) in planes.iter_mut().zip(&mut written) {
            let Some((views, output, stride)) = slot else {
                continue;
            };
            let stride = *stride;
            let at = row as usize * stride + col as usize;
            let Some(output) = output
                .get_mut(at..)
                .filter(|output| (size - 1) * stride + size <= output.len())
            else {
                continue;
            };
            if block::compound(backend, *views, windows, bounds, clip, output, stride) {
                written[index / 64 % 4] |= 1 << (index % 64);
            }
        }
    }
    written
}
