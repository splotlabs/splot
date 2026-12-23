// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Fused § 7.13.3.18 prediction of 4x4 and 8x8 compound cells.

use super::block::{self, Window};
use super::{CellPlacement, InterpolationFilter};
use crate::PlaneSlice;
use crate::format::ReconSample;
use crate::intra_dc_math::IntraLaneSample;
use fearless_simd::{Simd, prelude::*, u8x16, u16x16};
use splot_core::simd::SimdBackend;

#[cfg(test)]
#[inline]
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

/// Combine sixteen samples at a time. For full-range words, weight the integer
/// and low four bits separately so both partial sums fit before rounding.
#[inline(always)]
fn fullpel_cell<S: Simd, T: IntraLaneSample, const W: usize, const ROWS: usize>(
    simd: S,
    sources: [(&[T], usize); 2],
    origins: [usize; 2],
    (forward, max): (i32, u16),
    output: &mut [T],
    stride: usize,
) {
    const {
        assert!(W * ROWS == 16);
    }
    let [a, b] = [0, 1].map(|i| {
        (
            sources[i].0.get(origins[i]..).unwrap_or_default(),
            sources[i].1,
        )
    });
    for first in (0..W).step_by(ROWS) {
        let load = |(src, step): (&[T], usize)| {
            let group = core::array::from_fn::<_, ROWS, _>(|i| {
                src.array_windows::<W>()
                    .nth((first + i) * step)
                    .copied()
                    .unwrap_or([T::default(); W])
            });
            group.as_flattened().as_chunks::<16>().0[0]
        };
        let (a, b) = (&load(a), &load(b));
        let mut out = [T::default(); 16];
        if forward == 8
            && let (Some(a), Some(b), Some(dst)) =
                (T::u8_slice(a), T::u8_slice(b), T::u8_slice_mut(&mut out))
        {
            let (a, b) = (u8x16::from_slice(simd, a), u8x16::from_slice(simd, b));
            ((a | b) - ((a ^ b) >> 1)).store_slice(dst);
        } else {
            let (a, b) = (T::load16(simd, a), T::load16(simd, b));
            let bytes = T::MAX_VALUE == u8::MAX as u16;
            let result = if forward == 8 {
                (a | b) - ((a ^ b) >> 1)
            } else {
                let front = u16x16::splat(simd, forward as u16);
                let back = u16x16::splat(simd, (16 - forward) as u16);
                let weight = |x: u16x16<S>, y: u16x16<S>| x * front + y * back;
                if bytes {
                    (weight(a, b) + 8) >> 4
                } else {
                    let low = u16x16::splat(simd, 15);
                    weight(a >> 4, b >> 4) + ((weight(a & low, b & low) + 8) >> 4)
                }
            };
            let result = if bytes {
                result
            } else {
                result.min(u16x16::splat(simd, max))
            };
            T::store16(simd, result, &mut out);
        }
        for (i, &row) in out.as_chunks::<W>().0.iter().enumerate() {
            if let Some(slot) = output
                .get_mut((first + i) * stride..)
                .and_then(<[T]>::first_chunk_mut::<W>)
            {
                *slot = row;
            }
        }
    }
}

#[inline]
pub(super) fn fullpel<T: IntraLaneSample>(
    backend: SimdBackend,
    sources: [(&[T], usize); 2],
    origins: [usize; 2],
    size: usize,
    clip: (i32, u16),
    output: &mut [T],
    stride: usize,
) -> bool {
    let 0..=16 = clip.0 else { return false };
    splot_core::with_simd!(backend, simd => {
        fullpel_simd(simd, sources, origins, size, clip, output, stride);
    });
    true
}

#[inline]
pub(super) fn fullpel_simd<S: Simd, T: IntraLaneSample>(
    simd: S,
    sources: [(&[T], usize); 2],
    origins: [usize; 2],
    size: usize,
    clip: (i32, u16),
    output: &mut [T],
    stride: usize,
) {
    splot_core::in_scope!(simd, {
        match (size, clip.0) {
            (4, 8) => {
                fullpel_cell::<_, _, 4, 4>(simd, sources, origins, (8, clip.1), output, stride);
            }
            (4, _) => fullpel_cell::<_, _, 4, 4>(simd, sources, origins, clip, output, stride),
            (_, 8) => {
                fullpel_cell::<_, _, 8, 2>(simd, sources, origins, (8, clip.1), output, stride);
            }
            _ => fullpel_cell::<_, _, 8, 2>(simd, sources, origins, clip, output, stride),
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
pub(crate) type Plane<'a, 'b, P> = CellPlane<'a, 'b, P, P>;
pub(crate) type Written = [[u64; PROGRAM_CELLS / 64]; 2];

/// The output `row, col` and placements of a cell.
pub(crate) type Cell = ([u32; 2], [CellPlacement; 2]);

/// The filter and size of the cells of a program, and the plane size of § 7.13.3.22 implicit masks.
pub(crate) type Shape = (usize, usize, Option<(usize, usize)>);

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
