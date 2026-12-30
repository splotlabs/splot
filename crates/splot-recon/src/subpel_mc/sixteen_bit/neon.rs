// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Unscaled § 7.13.3.18 interpolation of 16-bit storage in NEON lanes.

#![allow(
    clippy::inline_always,
    reason = "measured register-cell placement helpers"
)]

use super::super::CellPlacement;
use super::super::block::{Block, Geometry, Sink, Taps, Window};
use super::super::cell::{Cell, Plane, Shape, Written, alone, cover, fullpel_simd};
use super::super::eight_bit::neon::{Reads, Sums, neon_tap_sums, reads, slide, sums32};
use super::super::rows::{self, Average, Out, Prep, Put};
use crate::PlaneSlice;
use core::arch::aarch64::*;
use fearless_simd::{Neon, SimdBase, SimdFrom, SimdNarrow, SimdWiden, i16x8, i32x4, i32x8, u16x8};

type ProgramPlane<'a, 'b> = ([&'b [u16]; 2], &'a mut [u16], usize);

#[inline]
pub(super) fn compound_windows(
    t: Neon,
    views: [&PlaneSlice<'_, u16>; 2],
    windows: &[Window; 2],
    bounds: [[i32; 4]; 2],
    clip: (i32, u16),
    output: &mut [u16],
    stride: usize,
) -> bool {
    let references = views.map(|view| (view.samples(), view.geometry()));
    let windows = [&windows[0], &windows[1]];
    windows_cell(t, references, windows, bounds, clip, output, stride)
}

#[inline]
pub(super) fn program(
    t: Neon,
    planes: &mut [Option<Plane<'_, '_, u16>>; 2],
    shape: &Shape,
    cells: &[Cell],
    clip: (i32, u16),
) -> Written {
    let Some((views, ..)) = &planes[0] else {
        return [[0; 4]; 2];
    };
    let geometry = views.map(PlaneSlice::geometry);
    let mut planes = planes.each_mut().map(|plane| {
        let (views, output, stride) = plane.as_mut()?;
        Some((
            [views[0].samples(), views[1].samples()],
            &mut **output,
            *stride,
        ))
    });
    run_cells(t, &mut planes, geometry, shape, cells, clip)
}

macro_rules! specialize {
    ($width:expr, $pairs:expr, $f:ident($($arg:expr),*)) => {
        match ($width, $pairs) {
            (4, 1) => $f::<4, 1, _>($($arg),*),
            (4, 2) => $f::<4, 2, _>($($arg),*),
            (4, 3) => $f::<4, 3, _>($($arg),*),
            (4, _) => $f::<4, 4, _>($($arg),*),
            (_, 1) => $f::<8, 1, _>($($arg),*),
            (_, 2) => $f::<8, 2, _>($($arg),*),
            (_, 3) => $f::<8, 3, _>($($arg),*),
            (_, _) => $f::<8, 4, _>($($arg),*),
        }
    };
}

const fn horizontal_pairs(count: usize) -> usize {
    count.next_multiple_of(2)
}

macro_rules! specialize_pairs {
    ($width:expr, $h:expr, $v:expr, $f:ident $args:tt) => {
        specialize_pairs!(@ $width, $h, $v, $f $args,
            [2 2, 2 3, 2 4],
            [2 2, 2 3, 4 2, 4 3, 4 4])
    };
    (@ $width:expr, $h:expr, $v:expr, $f:ident $args:tt, [$($h4:literal $v4:literal),*], [$($h8:literal $v8:literal),*]) => {
        match ($width == 4, horizontal_pairs($h), $v) {
            $((true, $h4, $v4) => $f::<4, $h4, $v4, _> $args,)*
            $((false, $h8, $v8) => $f::<8, $h8, $v8, _> $args,)*
            _ => {}
        }
    };
}

fearless_simd::kernel! {
    #[inline]
    pub(super) fn predict(t: Neon, block: &Block<'_, u16>, sink: &mut Sink<'_>) {
        let w = block.w;
        match sink {
            Sink::PutWide { output, stride, max } => shapes(t, block, &mut Put { output, stride: *stride }, *max),
            Sink::Prep { output, stride, .. } => shapes(t, block, &mut Prep { output, stride: *stride }, 0),
            Sink::PrepNarrow { output, stride } => shapes(t, block, &mut Prep { output, stride: *stride }, 0),
            Sink::AverageWide { pred0, forward, output, stride, max } =>
                shapes(t, block, &mut Average { pred0, w, forward: *forward, output, stride: *stride }, *max),
            Sink::AverageWideNarrow { pred0, forward, output, stride, max } =>
                shapes(t, block, &mut Average { pred0, w, forward: *forward, output, stride: *stride }, *max),
            Sink::Put { .. } | Sink::Average { .. } | Sink::AverageNarrow { .. } => {}
        }
    }
}

fearless_simd::kernel! {
    #[inline]
    pub(super) fn compound_cell(t: Neon, blocks: [&Block<'_, u16>; 2], clip: (i32, u16), output: &mut [u16], stride: usize) {
        let (forward, max) = (clip.0, vdupq_n_u16(clip.1));
        let reads = blocks.map(|b| Reads { base: b.origin, stride: b.stride, ..Reads::default() });
        let [a, b] = blocks;
        let placed = [(reads[0], false, a.horizontal, a.vertical), (reads[1], false, b.horizontal, b.vertical)];
        let cells = [(a.source, &placed[0]), (b.source, &placed[1])];
        if a.w == 4 { store_cell::<4>(t, cells, [0; 2], forward, max, output, stride); }
        else { store_cell::<8>(t, cells, [0; 2], forward, max, output, stride); }
    }
}

fearless_simd::kernel! {
    #[inline]
    fn run_cells(t: Neon, planes: &mut [Option<ProgramPlane<'_, '_>>; 2], geometry: [Geometry; 2], shape: &Shape, cells: &[Cell], clip: (i32, u16)) -> Written {
        let &(filter, size, frame) = shape;
        if size == 4 { run_program::<4>(t, planes, geometry, (filter, frame), cells, clip) }
        else { run_program::<8>(t, planes, geometry, (filter, frame), cells, clip) }
    }
}

fearless_simd::kernel! {
    #[inline]
    fn windows_cell(t: Neon, references: [(&[u16], Geometry); 2], windows: [&Window; 2], bounds: [[i32; 4]; 2], clip: (i32, u16), output: &mut [u16], stride: usize) -> bool {
        let max = vdupq_n_u16(clip.1);
        let sources = references.map(|(source, _)| source);
        let geometry = references.map(|(_, geometry)| geometry);
        macro_rules! cell {
            ($w:literal) => {{
                let (Some(a), Some(b)) = (place_window::<$w>(windows[0], bounds[0], geometry[0]), place_window::<$w>(windows[1], bounds[1], geometry[1])) else { return false };
                store_placed::<$w>(t, sources, ([&a, &b], [0; 2]), clip.0, max, output, stride);
                true
            }};
        }
        if windows[0].w == 4 { cell!(4) } else { cell!(8) }
    }
}

#[inline]
#[target_feature(enable = "neon")]
fn store_placed<const W: usize>(
    t: Neon,
    sources: [&[u16]; 2],
    (placed, alone): ([&Placed; 2], [u64; 2]),
    forward: i32,
    max: uint16x8_t,
    output: &mut [u16],
    stride: usize,
) {
    let still = |placed: &Placed| !placed.1 && placed.2.is_none() && placed.3.is_none();
    let [a, b] = placed;
    if still(a) && still(b) && alone == [0; 2] && (0..=16).contains(&forward) {
        let sources = [(sources[0], a.0.stride), (sources[1], b.0.stride)];
        let clip = (forward, vgetq_lane_u16::<0>(max));
        fullpel_simd(t, sources, [a.0.base, b.0.base], W, clip, output, stride);
        return;
    }
    let cells = [(sources[0], a), (sources[1], b)];
    store_cell::<W>(t, cells, alone, forward, max, output, stride);
}

#[inline(never)]
#[target_feature(enable = "neon")]
fn run_program<const W: usize>(
    t: Neon,
    planes: &mut [Option<ProgramPlane<'_, '_>>; 2],
    geometry: [Geometry; 2],
    (filter, frame): (usize, Option<(usize, usize)>),
    cells: &[Cell],
    (forward, max): (i32, u16),
) -> Written {
    let mut written = [[0u64; 4]; 2];
    let max = vdupq_n_u16(max);
    for (index, &([row, col], ref placements)) in cells.iter().enumerate() {
        let alone = alone(placements, W, frame);
        let (Some(a), Some(b)) = (
            place::<W>(filter, placements[0], geometry[0]),
            place::<W>(filter, placements[1], geometry[1]),
        ) else {
            continue;
        };
        for (plane, written) in planes.iter_mut().zip(&mut written) {
            let Some((sources, output, stride)) = plane else {
                continue;
            };
            let at = row as usize * *stride + col as usize;
            let Some(output) = output
                .get_mut(at..)
                .filter(|output| (W - 1) * *stride + W <= output.len())
            else {
                continue;
            };
            let placed = ([&a, &b], alone);
            store_placed::<W>(t, *sources, placed, forward, max, output, *stride);
            written[index / 64 % 4] |= 1 << (index % 64);
        }
    }
    written
}

#[inline(always)]
fn place<const W: usize>(
    filter: usize,
    (start, bounds): CellPlacement,
    geometry: Geometry,
) -> Option<Placed> {
    place_window::<W>(
        &Window::of_filters([filter; 2], W, W, start),
        bounds,
        geometry,
    )
}

#[inline(always)]
fn place_window<const W: usize>(
    window: &Window,
    bounds: [i32; 4],
    geometry: Geometry,
) -> Option<Placed> {
    if W == 4 && pairs(window.horizontal).max(pairs(window.vertical)) > 2 {
        return None;
    }
    let wide = W == 8 && window.horizontal.is_some();
    let (reads, clamped) = reads(window, geometry, bounds, if wide { 16 } else { 8 })?;
    Some((reads, clamped, window.horizontal, window.vertical))
}

#[inline(always)]
fn pairs(taps: Option<&Taps>) -> usize {
    taps.map_or(0, |taps| taps.count)
}

#[inline]
#[target_feature(enable = "neon")]
fn pass_weights(t: Neon, taps: Option<&Taps>) -> int16x8_t {
    taps.map_or(vdupq_n_s16(0), |taps| weights(t, taps))
}

const LANES: [i16; 8] = [0, 1, 2, 3, 4, 5, 6, 7];

macro_rules! by_pairs {
    ($h:expr, $v:expr, $c:expr, $f:ident::<$w:literal> $args:tt, [$($hh:literal $vv:literal),*]) => {
        match ($h, $v, $c) {
            $(($hh, $vv, false) => $f::<$w, $hh, $vv, false> $args,)*
            $(($hh, $vv, true) => $f::<$w, $hh, $vv, true> $args,)*
            _ => [(vdupq_n_s32(0), vdupq_n_s32(0)); $w],
        }
    };
}

type Placed = (Reads, bool, Option<&'static Taps>, Option<&'static Taps>);

type CellReads<'a> = (&'a [u16], &'a Placed);

macro_rules! def_cell_of {
    ($name:ident, $w:literal, [$($h:literal $v:literal),+]) => {
        #[inline]
        #[target_feature(enable = "neon")]
        fn $name(t: Neon, (source, placed): CellReads<'_>) -> [Sums; $w] {
            let (_, clamped, horizontal, vertical) = *placed;
            let weights = (pass_weights(t, horizontal), pass_weights(t, vertical));
            by_pairs!(
                horizontal_pairs(pairs(horizontal)),
                pairs(vertical),
                clamped,
                cell::<$w>(t, source, &placed.0, weights),
                [$($h $v),+]
            )
        }
    };
}

def_cell_of!(cell_of4, 4, [0 0, 0 1, 0 2, 2 0, 2 1, 2 2]);
def_cell_of!(cell_of8, 8, [
    0 0, 0 1, 0 2, 0 3, 0 4, 2 0, 2 1, 2 2, 2 3, 4 0, 4 2, 4 3, 4 4
]);

#[inline(never)]
#[target_feature(enable = "neon")]
fn cell<const W: usize, const H: usize, const V: usize, const C: bool>(
    t: Neon,
    source: &[u16],
    reads: &Reads,
    (h_weights, v_weights): (int16x8_t, int16x8_t),
) -> [Sums; W] {
    let mut groups = [(vdupq_n_s32(0), vdupq_n_s32(0)); W];
    let Reads {
        base,
        stride,
        top,
        first,
        last,
        columns: [start, low, high],
    } = *reads;
    let at = |row: usize| {
        if C {
            base + top.saturating_add(row as i32).max(first).min(last) as usize * stride
        } else {
            base + row * stride
        }
    };
    let rows = if V > 0 { W + 2 * V - 1 } else { W };
    let gather = C.then(|| {
        [0, 8].map(|offset| {
            let lanes = vaddq_s16(
                vdupq_n_s16(start + offset),
                i16x8::load_array(t, LANES).into(),
            );
            let index = vminq_s16(vmaxq_s16(lanes, vdupq_n_s16(low)), vdupq_n_s16(high));
            vreinterpretq_u8_s16(vmlaq_n_s16(vdupq_n_s16(0x100), index, 0x202))
        })
    });
    let gather8 = |x: int16x8_t| match gather {
        Some(g) => vreinterpretq_s16_u8(vqtbl1q_u8(vreinterpretq_u8_s16(x), g[0])),
        None => x,
    };
    let load8 = |at| {
        source
            .get(at..)
            .and_then(|r| row8(t, r))
            .unwrap_or(vdupq_n_s16(0))
    };
    if W == 8 {
        let z = vdupq_n_s16(0);
        let mut lines = [z; 15];
        let lead = rows - W;
        unroll!(row < rows, [0 1 2 3 4 5 6 7 8 9 10 11 12 13 14] => {
            if H > 0 {
                let src = source.get(at(row)..);
                let (low, high) = if let Some(g) = gather {
                    let (a, b) = src.and_then(|r| row16(t, r)).unwrap_or((z, z));
                    let table = uint8x16x2_t(vreinterpretq_u8_s16(a), vreinterpretq_u8_s16(b));
                    let [a, b] = g.map(|idx| vreinterpretq_s16_u8(vqtbl2q_u8(table, idx)));
                    sums32::<H>(h_weights, |k| slide(a, b, k))
                } else if let Some(line) = src.and_then(<[u16]>::first_chunk::<16>) {
                    sums32::<H>(h_weights, |k| {
                        vreinterpretq_s16_u16(u16x8::from_slice(t, &line[k..k + 8]).into())
                    })
                } else {
                    (vdupq_n_s32(0), vdupq_n_s32(0))
                };
                if V > 0 {
                    lines[row] = vrshrn_high_n_s32::<3>(vrshrn_n_s32::<3>(low), high);
                } else {
                    groups[row] = (vrshrq_n_s32::<3>(low), vrshrq_n_s32::<3>(high));
                }
            } else {
                lines[row] = gather8(load8(at(row)));
            }
            if V > 0 && let Some(y) = row.checked_sub(lead) {
                let (low, high) = sums32::<V>(v_weights, |k| lines[y + k]);
                groups[y] = if H == 0 {
                    (vrshrq_n_s32::<3>(low), vrshrq_n_s32::<3>(high))
                } else {
                    (vrshrq_n_s32::<7>(low), vrshrq_n_s32::<7>(high))
                };
            } else if H == 0 && V == 0 {
                let x = lines[row];
                groups[row] = (vshll_n_s16::<4>(vget_low_s16(x)), vshll_high_n_s16::<4>(x));
            }
        });
        return groups;
    }
    let mut lines = [vdup_n_s16(0); 7];
    let mut first = [vdupq_n_s32(0); 4];
    unroll!(row < rows, [0 1 2 3 4 5 6] => {
        let a = gather8(load8(at(row)));
        if H > 0 {
            let sums = sums4::<H>(h_weights, |k| vget_low_s16(slide(a, a, k)));
            if V > 0 {
                lines[row] = vrshrn_n_s32::<3>(sums);
            } else {
                first[row] = vrshrq_n_s32::<3>(sums);
            }
        } else {
            lines[row] = vget_low_s16(a);
        }
    });
    unroll!(row < 4, [0 1 2 3] => {
        let line = |k: usize| lines[row + k];
        first[row] = match (H, V) {
            (0, 0) => vshll_n_s16::<4>(lines[row]),
            (0, _) => vrshrq_n_s32::<3>(sums4::<V>(v_weights, line)),
            (_, 0) => first[row],
            _ => vrshrq_n_s32::<7>(sums4::<V>(v_weights, line)),
        };
    });
    groups[0] = (first[0], first[1]);
    groups[1] = (first[2], first[3]);
    groups
}

#[inline]
#[target_feature(enable = "neon")]
fn store_cell<const W: usize>(
    t: Neon,
    cells: [CellReads<'_>; 2],
    alone: [u64; 2],
    forward: i32,
    max: uint16x8_t,
    output: &mut [u16],
    stride: usize,
) {
    if W == 4 {
        let [first, second] = cover_sums(t, [cell_of4(t, cells[0]), cell_of4(t, cells[1])], alone);
        blend_cell::<4, 2>(t, &first, &second, forward, max, output, stride);
    } else {
        let [first, second] = cover_sums(t, [cell_of8(t, cells[0]), cell_of8(t, cells[1])], alone);
        blend_cell::<8, 8>(t, &first, &second, forward, max, output, stride);
    }
}

#[inline(always)]
fn cover_sums<const W: usize>(t: Neon, sums: [[Sums; W]; 2], alone: [u64; 2]) -> [[Sums; W]; 2] {
    let pairs = sums.map(|sums| sums.map(|(low, high)| int32x4x2_t(low, high)));
    cover::<_, i32x8<_>, _, W>(t, pairs, alone).map(|sums| sums.map(|pair| (pair.0, pair.1)))
}

#[inline]
#[target_feature(enable = "neon")]
fn blend_cell<const W: usize, const G: usize>(
    t: Neon,
    first: &[Sums; W],
    second: &[Sums; W],
    forward: i32,
    max: uint16x8_t,
    output: &mut [u16],
    stride: usize,
) {
    let Some((mut rows, last)) = super::super::rows::rows_mut(output, 0, stride, W, W) else {
        return;
    };
    let mut last = Some(last);
    let mut put = |values| {
        let a = rows.next().or_else(|| last.take());
        let b = if W == 4 {
            rows.next().or_else(|| last.take())
        } else {
            None
        };
        if let Some(a) = a
            && (W == 8 || b.is_some())
        {
            store_u16(t, a, b, vminq_u16(values, max));
        }
    };
    unroll!(group < G, [0 1 2 3 4 5 6 7] => {
        put(blend(first[group], second[group], forward));
    });
}

#[inline]
#[target_feature(enable = "neon")]
fn weights(t: Neon, taps: &Taps) -> int16x8_t {
    vreinterpretq_s16_s32(i32x4::load_array_ref(t, &taps.full).into())
}

#[inline]
#[target_feature(enable = "neon")]
fn sums4<const P: usize>(weights: int16x8_t, mut row: impl FnMut(usize) -> int16x4_t) -> int32x4_t {
    neon_tap_sums!(
        P,
        vmull_laneq_s16::<0>(row(0), weights),
        row,
        weights,
        vmlal_laneq_s16
    )
}

#[inline]
#[target_feature(enable = "neon")]
fn round((low, high): Sums, shift: int32x4_t) -> Sums {
    (vrshlq_s32(low, shift), vrshlq_s32(high, shift))
}

#[inline]
#[target_feature(enable = "neon")]
fn eighths(weights: int16x8_t) -> uint16x8_t {
    vshrq_n_u16::<3>(vreinterpretq_u16_s16(weights))
}

#[inline]
#[target_feature(enable = "neon")]
fn bilinear(a: int16x8_t, b: int16x8_t, eighths: uint16x8_t) -> uint16x8_t {
    let first = vmulq_laneq_u16::<0>(vreinterpretq_u16_s16(a), eighths);
    vmlaq_laneq_u16::<1>(first, vreinterpretq_u16_s16(b), eighths)
}

#[inline]
#[target_feature(enable = "neon")]
fn blend((first, second): Sums, (low, high): Sums, forward: i32) -> uint16x8_t {
    if forward == 8 {
        let low = vqrshrun_n_s32::<5>(vaddq_s32(first, low));
        return vqrshrun_high_n_s32::<5>(low, vaddq_s32(second, high));
    }
    let blend = |pred, value| vmlaq_n_s32(vmulq_n_s32(pred, forward), value, 16 - forward);
    vqrshrun_high_n_s32::<8>(vqrshrun_n_s32::<8>(blend(first, low)), blend(second, high))
}

#[inline]
#[target_feature(enable = "neon")]
fn shapes(t: Neon, block: &Block<'_, u16>, out: &mut impl WordOut, max: u16) {
    let width = if block.w == 4 { 4 } else { 8 };
    match (block.horizontal, block.vertical) {
        (Some(taps), None) => match (width, taps.count) {
            (4, 1) => horizontal::<4, 1, _>(t, block, taps, out, max),
            (4, _) => horizontal::<4, 2, _>(t, block, taps, out, max),
            (_, 1) => horizontal::<8, 1, _>(t, block, taps, out, max),
            (_, 2) => horizontal::<8, 2, _>(t, block, taps, out, max),
            (_, 3) => horizontal::<8, 3, _>(t, block, taps, out, max),
            (_, _) => horizontal::<8, 4, _>(t, block, taps, out, max),
        },
        (None, Some(taps)) => specialize!(width, taps.count, vertical(t, block, taps, out, max)),
        (Some(h_taps), Some(v_taps)) => {
            if h_taps.count == 1 && v_taps.count == 1 {
                let pair = (eighths(weights(t, h_taps)), eighths(weights(t, v_taps)));
                if width == 4 {
                    bilinear_two_pass::<4, _>(t, block, pair, out, max);
                } else {
                    bilinear_two_pass::<8, _>(t, block, pair, out, max);
                }
                return;
            }
            specialize_pairs!(
                width,
                h_taps.count,
                v_taps.count,
                two_pass(t, block, (h_taps, v_taps), out, max)
            );
        }
        (None, None) => {}
    }
}

trait WordOut: Out {
    fn first(t: Neon, _: &Self::Row<'_>, _: Option<&Self::Row<'_>>) -> Sums {
        (i32x4::splat(t, 0).into(), i32x4::splat(t, 0).into())
    }
    fn words(_: Neon, _: Self::Row<'_>, _: Option<Self::Row<'_>>, _: uint16x8_t) {}
    fn sums(_: Neon, _: Self::Row<'_>, _: Option<Self::Row<'_>>, _: Sums) {}
}

#[inline(always)]
fn store_u16(t: Neon, a: &mut [u16], b: Option<&mut [u16]>, values: uint16x8_t) {
    if let Some(b) = b {
        super::super::rows::store_pair(a, b, u16x8::<Neon>::simd_from(t, values).to_array());
    } else if let Some(slot) = a.first_chunk_mut::<8>() {
        u16x8::<Neon>::simd_from(t, values).store_array(slot);
    }
}

impl WordOut for Put<'_, u16> {
    #[inline(always)]
    fn words(t: Neon, a: &mut [u16], b: Option<&mut [u16]>, values: uint16x8_t) {
        store_u16(t, a, b, values);
    }
}

impl WordOut for Prep<'_, i32> {
    #[inline(always)]
    fn sums(t: Neon, a: &mut [i32], b: Option<&mut [i32]>, (low, high): Sums) {
        let store = |slot: Option<&mut [i32; 4]>, lanes| {
            if let Some(slot) = slot {
                i32x4::<Neon>::simd_from(t, lanes).store_array(slot);
            }
        };
        if let Some(b) = b {
            store(a.first_chunk_mut(), low);
            store(b.first_chunk_mut(), high);
        } else if let Some(slot) = a.first_chunk_mut::<8>() {
            let (lo, hi) = slot.split_at_mut(4);
            store(lo.first_chunk_mut(), low);
            store(hi.first_chunk_mut(), high);
        }
    }
}

impl WordOut for Prep<'_, i16> {
    #[inline(always)]
    fn sums(t: Neon, a: &mut [i16], b: Option<&mut [i16]>, (low, high): Sums) {
        let bias = i32x4::splat(t, super::super::COMPOUND_BIAS_10BIT);
        let values = (i32x4::simd_from(t, low) - bias).narrow(i32x4::simd_from(t, high) - bias);
        if let Some(b) = b {
            super::super::rows::store_pair(a, b, values.to_array());
        } else if let Some(slot) = a.first_chunk_mut::<8>() {
            values.store_array(slot);
        }
    }
}

impl WordOut for Average<'_, i16, u16> {
    #[inline(always)]
    fn first(t: Neon, (a, _): &(&[i16], &mut [u16]), b: Option<&(&[i16], &mut [u16])>) -> Sums {
        let bias = i32x4::splat(t, super::super::COMPOUND_BIAS_10BIT);
        let half = |l: Option<&[i16; 4]>| {
            let (lo, _) = l
                .map_or(i16x8::splat(t, 0), |l| {
                    i16x8::load_array(t, [l[0], l[1], l[2], l[3], 0, 0, 0, 0])
                })
                .widen();
            (lo + bias).into()
        };
        if let Some((b, _)) = b {
            return (half(a.first_chunk()), half(b.first_chunk()));
        }
        a.first_chunk::<8>()
            .map_or((bias.into(), bias.into()), |c| {
                let (lo, hi) = i16x8::load_array_ref(t, c).widen();
                ((lo + bias).into(), (hi + bias).into())
            })
    }
    #[inline(always)]
    fn words(
        t: Neon,
        (_, a): (&[i16], &mut [u16]),
        b: Option<(&[i16], &mut [u16])>,
        v: uint16x8_t,
    ) {
        store_u16(t, a, b.map(|(_, b)| b), v);
    }
}

impl WordOut for Average<'_, i32, u16> {
    #[inline(always)]
    fn first(t: Neon, (a, _): &(&[i32], &mut [u16]), b: Option<&(&[i32], &mut [u16])>) -> Sums {
        let lanes = |l: Option<&[i32; 4]>| {
            l.map_or(i32x4::splat(t, 0), |l| i32x4::load_array_ref(t, l))
                .into()
        };
        if let Some((b, _)) = b {
            return (lanes(a.first_chunk()), lanes(b.first_chunk()));
        }
        a.first_chunk::<8>()
            .map_or((lanes(None), lanes(None)), |c| {
                (lanes(c.first_chunk()), lanes(c.last_chunk()))
            })
    }
    #[inline(always)]
    fn words(
        t: Neon,
        (_, a): (&[i32], &mut [u16]),
        b: Option<(&[i32], &mut [u16])>,
        v: uint16x8_t,
    ) {
        store_u16(t, a, b.map(|(_, b)| b), v);
    }
}

macro_rules! store_out {
    ($O:ty, $t:expr, $clip:expr, $row:expr, $values:expr, $sums:expr) => {{
        let ((forward, max), (a, b)) = ($clip, $row);
        if <$O>::PUT {
            <$O>::words($t, a, b, vminq_u16($values, max));
        } else if <$O>::AVERAGE {
            let first = <$O>::first($t, &a, b.as_ref());
            <$O>::words($t, a, b, vminq_u16(blend(first, $sums, forward), max));
        } else {
            <$O>::sums($t, a, b, $sums);
        }
    }};
}

#[inline]
#[target_feature(enable = "neon")]
fn clip(out: &impl Out, max: u16) -> (i32, uint16x8_t) {
    (out.forward(), vdupq_n_u16(max))
}

#[inline]
#[target_feature(enable = "neon")]
fn narrow<const S: i32>((low, high): Sums) -> uint16x8_t {
    vqrshrun_high_n_s32::<S>(vqrshrun_n_s32::<S>(low), high)
}

#[inline]
#[target_feature(enable = "neon")]
fn widen(s: uint16x8_t) -> Sums {
    (
        vreinterpretq_s32_u32(vmovl_u16(vget_low_u16(s))),
        vreinterpretq_s32_u32(vmovl_high_u16(s)),
    )
}

#[inline]
#[target_feature(enable = "neon")]
fn row8(t: Neon, row: &[u16]) -> Option<int16x8_t> {
    Some(vreinterpretq_s16_u16(
        u16x8::load_array_ref(t, row.first_chunk::<8>()?).into(),
    ))
}

#[inline]
#[target_feature(enable = "neon")]
fn row16(t: Neon, row: &[u16]) -> Option<(int16x8_t, int16x8_t)> {
    let c = row.first_chunk::<16>()?;
    Some((
        vreinterpretq_s16_u16(u16x8::load_array_ref(t, c.first_chunk()?).into()),
        vreinterpretq_s16_u16(u16x8::load_array_ref(t, c.last_chunk()?).into()),
    ))
}

#[inline]
#[target_feature(enable = "neon")]
fn vsum<const P: usize>(
    weights: int16x8_t,
    eighths: uint16x8_t,
    tap: impl Fn(usize) -> int16x8_t,
) -> Sums {
    if P == 1 {
        widen(bilinear(tap(0), tap(1), eighths))
    } else {
        sums32::<P>(weights, tap)
    }
}

#[inline]
#[target_feature(enable = "neon")]
fn ring_tap<const V: usize>(
    phase: usize,
    ring: &[int16x8_t; 8],
    next: int16x8_t,
    k: usize,
) -> int16x8_t {
    if k + 1 < 2 * V {
        ring[(phase + k) % (2 * V)]
    } else {
        next
    }
}

#[inline]
#[target_feature(enable = "neon")]
fn pair_tap<const V: usize>(ring: &[int16x8_t; 4], next: int16x8_t, k: usize) -> int16x8_t {
    let pair = |k: usize| if k < V { ring[k] } else { next };
    if k.is_multiple_of(2) {
        pair(k / 2)
    } else {
        vextq_s16::<4>(pair(k / 2), pair(k / 2 + 1))
    }
}

#[inline(never)]
#[target_feature(enable = "neon")]
fn horizontal<const W: usize, const P: usize, O: WordOut>(
    t: Neon,
    block: &Block<'_, u16>,
    taps: &Taps,
    out: &mut O,
    max: u16,
) {
    let (weights, clip) = (weights(t, taps), clip(out, max));
    let (eighths, round0) = (eighths(weights), vdupq_n_s32(-3));
    let none = (vdupq_n_s32(0), vdupq_n_s32(0));
    if W == 4 {
        let row_sums = |row: &[u16]| {
            row8(t, row).map(|a| {
                vrshlq_s32(
                    sums4::<P>(weights, |k| vget_low_s16(slide(a, a, k))),
                    round0,
                )
            })
        };
        let line = |a: &[u16], b: &[u16]| -> Option<Sums> {
            if P == 1 {
                let (a, b) = (row8(t, a)?, row8(t, b)?);
                let pair = |x, y| vcombine_s16(vget_low_s16(x), vget_low_s16(y));
                return Some(widen(bilinear(
                    pair(a, b),
                    pair(vextq_s16::<1>(a, a), vextq_s16::<1>(b, b)),
                    eighths,
                )));
            }
            Some((row_sums(a)?, row_sums(b)?))
        };
        rows::pairs::<u16, _, _, O, 0>(
            block,
            out,
            8,
            none,
            line,
            |_, next| next,
            |a, b, x| store_out!(O, t, clip, (a, Some(b)), narrow::<4>(x), x),
        );
        return;
    }
    let line = |row: &[u16]| {
        row16(t, row).map(|(a, b)| {
            if P == 1 {
                widen(bilinear(a, slide(a, b, 1), eighths))
            } else {
                round(sums32::<P>(weights, |k| slide(a, b, k)), round0)
            }
        })
    };
    rows::strips::<u16, _, _, O, 0>(
        block,
        out,
        (8, 16),
        none,
        line,
        |_, _, next| next,
        |r, x| store_out!(O, t, clip, (r, None), narrow::<4>(x), x),
    );
}

#[inline(never)]
#[target_feature(enable = "neon")]
fn vertical<const W: usize, const P: usize, O: WordOut>(
    t: Neon,
    block: &Block<'_, u16>,
    taps: &Taps,
    out: &mut O,
    max: u16,
) {
    let (weights, clip) = (weights(t, taps), clip(out, max));
    let (eighths, shift) = (eighths(weights), vdupq_n_s32(-3));
    let finish = |y| {
        if P == 1 {
            (narrow::<4>(y), y)
        } else {
            (narrow::<7>(y), round(y, shift))
        }
    };
    let z = vdupq_n_s16(0);
    if W == 4 {
        let line = |a: &[u16], b: &[u16]| {
            Some(vcombine_s16(
                vget_low_s16(row8(t, a)?),
                vget_low_s16(row8(t, b)?),
            ))
        };
        let v = |ring: &[int16x8_t; 4], next| {
            vsum::<P>(weights, eighths, |k| pair_tap::<P>(ring, next, k))
        };
        rows::pairs::<u16, _, _, O, P>(block, out, 8, z, line, v, |a, b, y| {
            let (val, s) = finish(y);
            store_out!(O, t, clip, (a, Some(b)), val, s);
        });
        return;
    }
    let v = |ph, ring: &[int16x8_t; 8], next| {
        vsum::<P>(weights, eighths, |k| ring_tap::<P>(ph, ring, next, k))
    };
    rows::strips::<u16, _, _, O, P>(
        block,
        out,
        (8, 8),
        z,
        |r| row8(t, r),
        v,
        |r, y| {
            let (val, s) = finish(y);
            store_out!(O, t, clip, (r, None), val, s);
        },
    );
}

#[inline(never)]
#[target_feature(enable = "neon")]
fn two_pass<const W: usize, const H: usize, const V: usize, O: WordOut>(
    t: Neon,
    block: &Block<'_, u16>,
    (h_taps, v_taps): (&Taps, &Taps),
    out: &mut O,
    max: u16,
) {
    let ((h_weights, v_weights), clip, shift) = (
        (weights(t, h_taps), weights(t, v_taps)),
        clip(out, max),
        vdupq_n_s32(-7),
    );
    let narrow3 = |(low, high): Sums| vrshrn_high_n_s32::<3>(vrshrn_n_s32::<3>(low), high);
    let z = vdupq_n_s16(0);
    if W == 4 {
        let row_sums = |row: &[u16]| {
            row8(t, row).map(|a| sums4::<H>(h_weights, |k| vget_low_s16(slide(a, a, k))))
        };
        let line = |a: &[u16], b: &[u16]| Some(narrow3((row_sums(a)?, row_sums(b)?)));
        let v =
            |ring: &[int16x8_t; 4], next| sums32::<V>(v_weights, |k| pair_tap::<V>(ring, next, k));
        rows::pairs::<u16, _, _, O, V>(block, out, 8, z, line, v, |a, b, y| {
            store_out!(O, t, clip, (a, Some(b)), narrow::<11>(y), round(y, shift));
        });
        return;
    }
    let line = |row: &[u16]| {
        row16(t, row).map(|(a, b)| narrow3(sums32::<H>(h_weights, |k| slide(a, b, k))))
    };
    let v = |ph, ring: &[int16x8_t; 8], next| {
        sums32::<V>(v_weights, |k| ring_tap::<V>(ph, ring, next, k))
    };
    rows::strips::<u16, _, _, O, V>(block, out, (8, 16), z, line, v, |r, y| {
        store_out!(O, t, clip, (r, None), narrow::<11>(y), round(y, shift));
    });
}

#[inline(never)]
#[target_feature(enable = "neon")]
fn bilinear_two_pass<const W: usize, O: WordOut>(
    t: Neon,
    block: &Block<'_, u16>,
    (h_eighths, v_eighths): (uint16x8_t, uint16x8_t),
    out: &mut O,
    max: u16,
) {
    let (v, clip, shift) = (
        vreinterpretq_s16_u16(v_eighths),
        clip(out, max),
        vdupq_n_s32(-4),
    );
    let sum = |a: int16x8_t, b: int16x8_t| -> Sums {
        (
            vmlal_laneq_s16::<1>(vmull_laneq_s16::<0>(vget_low_s16(a), v), vget_low_s16(b), v),
            vmlal_high_laneq_s16::<1>(vmull_high_laneq_s16::<0>(a, v), b, v),
        )
    };
    let bilinear_row =
        |a: int16x8_t, b: int16x8_t| vreinterpretq_s16_u16(bilinear(a, slide(a, b, 1), h_eighths));
    let z = vdupq_n_s16(0);
    if W == 4 {
        let half = |row: &[u16]| row8(t, row).map(|a| vget_low_s16(bilinear_row(a, a)));
        let line = |a: &[u16], b: &[u16]| Some(vcombine_s16(half(a)?, half(b)?));
        let vert = |ring: &[int16x8_t; 4], next| sum(ring[0], vextq_s16::<4>(ring[0], next));
        rows::pairs::<u16, _, _, O, 1>(block, out, 8, z, line, vert, |a, b, y| {
            store_out!(O, t, clip, (a, Some(b)), narrow::<8>(y), round(y, shift));
        });
        return;
    }
    let line = |row: &[u16]| row16(t, row).map(|(a, b)| bilinear_row(a, b));
    let vert = |phase: usize, ring: &[int16x8_t; 8], next| sum(ring[phase % 2], next);
    rows::strips::<u16, _, _, O, 1>(block, out, (8, 16), z, line, vert, |r, y| {
        store_out!(O, t, clip, (r, None), narrow::<8>(y), round(y, shift));
    });
}
