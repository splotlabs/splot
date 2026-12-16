// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The unscaled § 7.13.3.18 convolution on 128-bit `i16` lanes, for every sample type and block width.

use super::block::{self, Block, Sample, Sink, Taps};
use super::{
    INTER_ROUND0, NUM_PHASES, NUM_TAPS, SCALE_SUBPEL_BITS, SUBPEL_FILTERS, SUBPEL_MASK,
    SubpelPredictParams, scaled_position,
};
use crate::PlaneSlice;
use fearless_simd::{Simd, i16x8, i32x4, prelude::*, u8x16, u16x8};
use splot_core::simd::SimdBackend;

pub(super) fn predict_staged<T: Sample>(
    backend: SimdBackend,
    block: &Block<'_, T>,
    sink: &mut Sink<'_>,
) {
    let len = block::stage_needed(block);
    block::with_stage(len, None, |stage| {
        predict(backend, block, sink, stage);
    });
}

#[derive(Clone, Copy)]
enum Src<'a> {
    U8(&'a [u8]),
    U16(&'a [u16]),
}

impl<'a> Src<'a> {
    fn of<T: crate::ReconSample>(samples: &'a [T]) -> Self {
        match T::u8_slice(samples) {
            Some(s) => Self::U8(s),
            None => Self::U16(T::u16_slice(samples).unwrap_or(&[])),
        }
    }

    #[inline]
    fn lanes<S: Simd>(self, simd: S, at: usize) -> i16x8<S> {
        let zero = || i16x8::splat(simd, 0);
        match self {
            Self::U8(s) => s
                .get(at..)
                .and_then(<[u8]>::first_chunk::<16>)
                .map_or_else(zero, |b| u8x16::load_array_ref(simd, b).widen().0.bitcast()),
            Self::U16(s) => s
                .get(at..)
                .and_then(<[u16]>::first_chunk::<8>)
                .map_or_else(zero, |v| u16x8::load_array_ref(simd, v).bitcast()),
        }
    }

    #[inline]
    fn lanes16<S: Simd>(self, simd: S, at: usize) -> (i16x8<S>, i16x8<S>) {
        match self {
            Self::U8(s) => match s.get(at..).and_then(<[u8]>::first_chunk::<16>) {
                Some(b) => {
                    let (lo, hi) = u8x16::load_array_ref(simd, b).widen();
                    (lo.bitcast(), hi.bitcast())
                }
                None => (i16x8::splat(simd, 0), i16x8::splat(simd, 0)),
            },
            Self::U16(_) => (self.lanes(simd, at), self.lanes(simd, at + 8)),
        }
    }

    #[inline]
    fn sample_i16(self, at: usize) -> i16 {
        match self {
            Self::U8(s) => s.get(at).map_or(0, |&v| i16::from(v)),
            Self::U16(s) => s.get(at).map_or(0, |&v| v as i16),
        }
    }
}

#[derive(Clone, Copy)]
struct RawBlock<'a> {
    source: Src<'a>,
    stride: usize,
    origin: usize,
    w: usize,
    h: usize,
    horizontal: Option<&'static Taps>,
    vertical: Option<&'static Taps>,
}

impl<'a> RawBlock<'a> {
    fn of<T: crate::ReconSample>(b: &Block<'a, T>) -> Self {
        Self {
            source: Src::of(b.source),
            stride: b.stride,
            origin: b.origin,
            w: b.w,
            h: b.h,
            horizontal: b.horizontal,
            vertical: b.vertical,
        }
    }

    const fn start(self, row: usize) -> usize {
        self.origin + row * self.stride
    }
}

pub(super) fn predict<T: crate::ReconSample>(
    backend: splot_core::simd::SimdBackend,
    block: &Block<'_, T>,
    sink: &mut Sink<'_>,
    stage: &mut [i16],
) {
    let raw = RawBlock::of(block);
    splot_core::with_simd!(backend, simd => run_raw(simd, &raw, sink, stage));
}

pub(super) fn compound_u16(
    backend: splot_core::simd::SimdBackend,
    blocks: [&Block<'_, u16>; 2],
    forward: i32,
    max: u16,
    stage: &mut [i16],
    output: &mut [u16],
    stride: usize,
) {
    if blocks
        .iter()
        .all(|b| b.horizontal.is_none() && b.vertical.is_none())
    {
        splot_core::with_simd!(backend, simd => {
            copy_compound_u16(simd, blocks, forward, max, output, stride);
        });
        return;
    }
    splot_core::with_simd!(backend, simd => {
        compound_u16_simd(simd, blocks, forward, max, stage, output, stride);
    });
}

#[inline]
pub(super) fn compound_u16_simd<S: Simd>(
    simd: S,
    blocks: [&Block<'_, u16>; 2],
    forward: i32,
    max: u16,
    stage: &mut [i16],
    output: &mut [u16],
    stride: usize,
) {
    let w = blocks[0].w;
    let mut pred0 = [0i32; 64];
    run(
        simd,
        blocks[0],
        &mut Sink::Prep {
            output: &mut pred0,
            stride: w,
        },
        stage,
    );
    run(
        simd,
        blocks[1],
        &mut Sink::AverageWide {
            pred0: &pred0,
            forward,
            output,
            stride,
            max,
        },
        stage,
    );
}

pub(super) fn copy_compound_u16<S: Simd>(
    simd: S,
    blocks: [&Block<'_, u16>; 2],
    forward: i32,
    max: u16,
    output: &mut [u16],
    stride: usize,
) {
    splot_core::in_scope!(simd, {
        let (w, h) = (blocks[0].w, blocks[0].h);
        let max_v = u16x8::splat(simd, max);
        let (f_v, b_v, max_i32) = (
            i16x8::splat(simd, forward as i16),
            i16x8::splat(simd, (16 - forward) as i16),
            i32::from(max),
        );
        let blend = |a: i16x8<S>, b: i16x8<S>| -> u16x8<S> {
            if forward == 8 {
                let (au, bu) = (a.bitcast::<u16x8<S>>(), b.bitcast::<u16x8<S>>());
                ((au | bu) - ((au ^ bu) >> 1)).min(max_v)
            } else {
                let ((a0, a1), (b0, b1)) = (a.widening_mul(f_v), b.widening_mul(b_v));
                let l0 = ((a0 + b0 + 8) >> 4).max(0).min(max_i32);
                let l1 = ((a1 + b1 + 8) >> 4).max(0).min(max_i32);
                l0.narrow(l1).bitcast()
            }
        };
        for row in 0..h {
            let (s0, s1, out_row) = (blocks[0].start(row), blocks[1].start(row), row * stride);
            if w.is_multiple_of(8)
                && let (Some(src0), Some(src1), Some(dst)) = (
                    blocks[0].source.get(s0..s0 + w),
                    blocks[1].source.get(s1..s1 + w),
                    output.get_mut(out_row..out_row + w),
                )
            {
                for ((slot, a), b) in dst
                    .as_chunks_mut::<8>()
                    .0
                    .iter_mut()
                    .zip(src0.as_chunks::<8>().0)
                    .zip(src1.as_chunks::<8>().0)
                {
                    let a = u16x8::load_array_ref(simd, a).bitcast();
                    let b = u16x8::load_array_ref(simd, b).bitcast();
                    blend(a, b).store_array(slot);
                }
                continue;
            }
            for col in (0..w).step_by(8) {
                let a = Src::U16(blocks[0].source).lanes(simd, s0 + col);
                let b = Src::U16(blocks[1].source).lanes(simd, s1 + col);
                store_wide(output, out_row + col, (w - col).min(8), blend(a, b));
            }
        }
    });
}

#[inline]
pub(super) fn run<S: Simd, T: crate::ReconSample>(
    simd: S,
    block: &Block<'_, T>,
    sink: &mut Sink<'_>,
    stage: &mut [i16],
) {
    run_raw(simd, &RawBlock::of(block), sink, stage);
}

fn run_raw<S: Simd>(simd: S, block: &RawBlock<'_>, sink: &mut Sink<'_>, stage: &mut [i16]) {
    splot_core::in_scope!(simd, {
        match (block.horizontal, block.vertical) {
            (None, None) => copy(simd, block, sink),
            (Some(taps), None) => horizontal(simd, block, taps, sink),
            (None, Some(taps)) => vertical(simd, block, taps, sink),
            (Some(h_taps), Some(v_taps)) => {
                let rows = block.h + v_taps.span() - 1;
                stage_rows(simd, block, h_taps, rows, stage);
                filter_stage(simd, block.w, block.h, v_taps, stage, sink);
            }
        }
    });
}

const SCALED_LINE: usize = 2 * (super::MAX_BLOCK_DIM - 1) + NUM_TAPS + 1;

static SCALED_TAPS: [[[i16; NUM_TAPS]; NUM_PHASES]; SUBPEL_FILTERS.len()] = {
    let mut taps = [[[0; NUM_TAPS]; NUM_PHASES]; SUBPEL_FILTERS.len()];
    let mut index = 0;
    while index < SUBPEL_FILTERS.len() * NUM_PHASES * NUM_TAPS {
        let (filter, phase, tap) = (
            index / (NUM_PHASES * NUM_TAPS),
            index / NUM_TAPS % NUM_PHASES,
            index % NUM_TAPS,
        );
        let value = SUBPEL_FILTERS[filter][phase][tap];
        assert!(value == value as i16 as i32);
        taps[filter][phase][tap] = value as i16;
        index += 1;
    }
    taps
};

pub(super) const fn scaled_stage(rows: usize, w: usize) -> usize {
    rows * w + 8 + SCALED_LINE + 8
}

pub(super) fn scaled<T: crate::ReconSample>(
    backend: splot_core::simd::SimdBackend,
    reference: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
    sink: &mut Sink<'_>,
    (stage, rows): (&mut [i16], usize),
) {
    let (src, stride) = (Src::of(reference.samples()), reference.stride_samples());
    splot_core::with_simd!(backend, simd => {
        scaled_with(simd, (src, stride), params, sink, (stage, rows));
    });
}

fn scaled_with<S: Simd>(
    simd: S,
    (ref_samples, ref_stride): (Src<'_>, usize),
    params: &SubpelPredictParams,
    sink: &mut Sink<'_>,
    (stage, rows): (&mut [i16], usize),
) {
    splot_core::in_scope!(simd, {
        let SubpelPredictParams {
            interp,
            w,
            h,
            start_x,
            start_y,
            step_x,
            step_y,
            first_x,
            first_y,
            last_x,
            last_y,
            ..
        } = *params;
        let (h_taps, v_taps) = (
            &SCALED_TAPS[interp.pass_index(w as u32) as usize],
            &SCALED_TAPS[interp.pass_index(h as u32) as usize],
        );
        let Some((stage, line)) = stage.split_at_mut_checked(rows * w + 8) else {
            return;
        };
        stage[rows * w..].fill(0);
        let origin = start_x >> SCALE_SUBPEL_BITS;
        let span = (scaled_position(start_x, step_x, w.saturating_sub(1)) >> SCALE_SUBPEL_BITS)
            - origin
            + NUM_TAPS as i32;
        let first_column = origin - 3;
        let left = (first_x - first_column).clamp(0, span);
        let right = (last_x + 1 - first_column).clamp(left, span);
        let (Ok(span), Ok(left), Ok(right)) = (
            usize::try_from(span),
            usize::try_from(left),
            usize::try_from(right),
        ) else {
            return;
        };
        if span > SCALED_LINE || line.len() < span + 8 {
            return;
        }
        let load = |lanes: &[i16], at: usize| {
            lanes
                .get(at..)
                .and_then(<[i16]>::first_chunk::<8>)
                .map_or(i16x8::splat(simd, 0), |v| i16x8::load_array_ref(simd, v))
        };
        let fold =
            |a: i32x4<S>, b: i32x4<S>| simd.unzip_low_i32x4(a, b) + simd.unzip_high_i32x4(a, b);
        let mut col_plan = [(0u16, 0u8); super::MAX_BLOCK_DIM];
        for (c, slot) in col_plan.iter_mut().take(w).enumerate() {
            let p = scaled_position(start_x, step_x, c);
            *slot = (
                ((p >> SCALE_SUBPEL_BITS) - origin) as u16,
                ((p >> 6) & SUBPEL_MASK) as u8,
            );
        }
        let last_col = col_plan[w - 1];
        for (r, row_out) in stage.chunks_exact_mut(w).enumerate().take(rows) {
            let ref_row = ((start_y >> SCALE_SUBPEL_BITS) + r as i32 - 3).clamp(first_y, last_y);
            let Ok(row_base) = usize::try_from(ref_row).map(|row| row * ref_stride) else {
                return;
            };
            let edge = |col: i32| {
                usize::try_from(col)
                    .ok()
                    .map_or(0, |col| ref_samples.sample_i16(row_base + col))
            };
            let Ok(inner_col) = usize::try_from(first_column + left as i32) else {
                return;
            };
            let inner_len = right - left;
            line[..left].fill(edge(first_x));
            line[right..span].fill(edge(last_x));
            if !widen_src_to_i16(
                simd,
                ref_samples,
                row_base + inner_col,
                inner_len,
                &mut line[left..right],
            ) {
                return;
            }
            for c in (0..w).step_by(4) {
                let dot = |lane: usize| {
                    let (at, phase) = col_plan
                        .get(c + lane)
                        .filter(|_| c + lane < w)
                        .copied()
                        .unwrap_or(last_col);
                    let taps = &h_taps[usize::from(phase)];
                    simd.pairwise_dot_product_i16x8(
                        load(line, usize::from(at)),
                        i16x8::load_array_ref(simd, taps),
                    )
                };
                let sums = (fold(fold(dot(0), dot(1)), fold(dot(2), dot(3)))
                    + (1 << (INTER_ROUND0 - 1)))
                    >> INTER_ROUND0;
                let values = sums.narrow(sums).to_array();
                for (slot, value) in row_out[c..].iter_mut().zip(&values[..4]) {
                    *slot = *value;
                }
            }
        }
        let round1 = sink.inter_round1();
        for r in 0..h {
            let p = scaled_position(start_y & ((1 << SCALE_SUBPEL_BITS) - 1), step_y, r);
            let taps = &v_taps[((p >> 6) & SUBPEL_MASK) as usize];
            let weights: [i16x8<S>; 8] = core::array::from_fn(|t| i16x8::splat(simd, taps[t]));
            let base = (p >> SCALE_SUBPEL_BITS) as usize;
            for col in (0..w).step_by(8) {
                let sums = tap_sums(4, &weights, |t| load(stage, (base + t) * w + col));
                emit(
                    simd,
                    sink,
                    w,
                    r,
                    col,
                    round(sums, 1 << (round1 - 1), round1),
                );
            }
        }
    });
}

fn widen_src_to_i16<S: Simd>(
    simd: S,
    src: Src<'_>,
    start: usize,
    len: usize,
    dst: &mut [i16],
) -> bool {
    let available = match src {
        Src::U8(s) => s.len(),
        Src::U16(s) => s.len(),
    };
    if start.checked_add(len).is_none_or(|end| end > available) {
        return false;
    }
    let n = len.min(dst.len());
    let dst = &mut dst[..n];
    let (chunks, tail) = dst.as_chunks_mut::<16>();
    for (i, out) in chunks.iter_mut().enumerate() {
        let (lo, hi) = src.lanes16(simd, start + i * 16);
        lo.store_slice(&mut out[..8]);
        hi.store_slice(&mut out[8..]);
    }
    let off = start + chunks.len() * 16;
    for (j, slot) in tail.iter_mut().enumerate() {
        *slot = src.sample_i16(off + j);
    }
    true
}

fn weights<S: Simd>(simd: S, taps: &Taps) -> [i16x8<S>; 8] {
    core::array::from_fn(|t| {
        let pair = taps.full[t / 2];
        let tap = if t % 2 == 0 {
            pair as i16
        } else {
            (pair >> 16) as i16
        };
        i16x8::splat(simd, tap)
    })
}

#[inline]
fn tap_sums<S: Simd>(
    pairs: usize,
    w: &[i16x8<S>; 8],
    mut row: impl FnMut(usize) -> i16x8<S>,
) -> (i32x4<S>, i32x4<S>) {
    let (mut lo, mut hi) = row(0).widening_mul(w[0]);
    let mut add = |t: usize| {
        let (l, h) = row(t).widening_mul(w[t]);
        lo += l;
        hi += h;
    };
    add(1);
    if pairs >= 2 {
        add(2);
        add(3);
    }
    if pairs >= 3 {
        add(4);
        add(5);
    }
    if pairs >= 4 {
        add(6);
        add(7);
    }
    (lo, hi)
}

#[inline]
fn tap_sums4<S: Simd>(
    pairs: usize,
    w: &[i16x8<S>; 8],
    mut row: impl FnMut(usize) -> i16x8<S>,
) -> i32x4<S> {
    let mut sum = row(0).widening_mul(w[0]).0 + row(1).widening_mul(w[1]).0;
    if pairs >= 2 {
        sum += row(2).widening_mul(w[2]).0 + row(3).widening_mul(w[3]).0;
    }
    if pairs >= 3 {
        sum += row(4).widening_mul(w[4]).0 + row(5).widening_mul(w[5]).0;
    }
    if pairs >= 4 {
        sum += row(6).widening_mul(w[6]).0 + row(7).widening_mul(w[7]).0;
    }
    sum
}

#[inline]
fn slide_ab<S: Simd>(a: i16x8<S>, b: i16x8<S>, t: usize) -> i16x8<S> {
    match t {
        0 => a,
        1 => a.slide::<1>(b),
        2 => a.slide::<2>(b),
        3 => a.slide::<3>(b),
        4 => a.slide::<4>(b),
        5 => a.slide::<5>(b),
        6 => a.slide::<6>(b),
        _ => a.slide::<7>(b),
    }
}

fn horizontal_sums_ab<S: Simd>(
    pairs: usize,
    a: i16x8<S>,
    b: i16x8<S>,
    weights: &[i16x8<S>; 8],
) -> (i32x4<S>, i32x4<S>) {
    tap_sums(pairs, weights, |t| slide_ab(a, b, t))
}

fn horizontal_sums4<S: Simd>(
    simd: S,
    pairs: usize,
    source: Src<'_>,
    start: usize,
    weights: &[i16x8<S>; 8],
) -> i32x4<S> {
    let (a, b) = if pairs <= 2 {
        let a = source.lanes(simd, start);
        (a, a)
    } else {
        source.lanes16(simd, start)
    };
    tap_sums4(pairs, weights, |t| slide_ab(a, b, t))
}

fn round<S: Simd>(
    (low, high): (i32x4<S>, i32x4<S>),
    bias: i32,
    shift: u32,
) -> (i32x4<S>, i32x4<S>) {
    ((low + bias) >> shift, (high + bias) >> shift)
}

fn copy<S: Simd>(simd: S, block: &RawBlock<'_>, sink: &mut Sink<'_>) {
    let (w, h) = (block.w, block.h);
    if let Sink::PutWide {
        output,
        stride,
        max,
    } = sink
    {
        let (stride, max_v) = (*stride, u16x8::splat(simd, *max));
        if w.is_multiple_of(8)
            && let Src::U16(source) = block.source
        {
            for row in 0..h {
                let (row_start, out_row) = (block.start(row), row * stride);
                if let (Some(src), Some(dst)) = (
                    source.get(row_start..row_start + w),
                    output.get_mut(out_row..out_row + w),
                ) {
                    for (slot, lanes) in dst
                        .as_chunks_mut::<8>()
                        .0
                        .iter_mut()
                        .zip(src.as_chunks::<8>().0)
                    {
                        *slot = *lanes;
                    }
                }
            }
            return;
        }
        for row in 0..h {
            let (row_start, out_row) = (block.start(row), row * stride);
            for col in (0..w).step_by(8) {
                let lanes = block
                    .source
                    .lanes(simd, row_start + col)
                    .bitcast::<u16x8<S>>()
                    .min(max_v);
                store_wide(output, out_row + col, (w - col).min(8), lanes);
            }
        }
        return;
    }
    let shift = if sink.is_put() { 0 } else { 4 };
    for row in 0..h {
        let row_start = block.start(row);
        for col in (0..w).step_by(8) {
            let (low, high) = block.source.lanes(simd, row_start + col).widen();
            emit(simd, sink, w, row, col, (low << shift, high << shift));
        }
    }
}

fn horizontal<S: Simd>(simd: S, block: &RawBlock<'_>, taps: &Taps, sink: &mut Sink<'_>) {
    let pairs = taps.count.clamp(1, 4);
    let weights = weights(simd, taps);
    let put = sink.is_put();
    if block.w <= 4 {
        for row in 0..block.h {
            let sum = horizontal_sums4(simd, pairs, block.source, block.start(row), &weights);
            let intermediate = (sum + 4) >> 3;
            let values = if put {
                (intermediate + 8) >> 4
            } else {
                intermediate
            };
            emit4(simd, sink, block.w, row, values);
        }
        return;
    }
    for row in 0..block.h {
        let row_start = block.start(row);
        let mut a = block.source.lanes(simd, row_start);
        for col in (0..block.w).step_by(8) {
            let b = block.source.lanes(simd, row_start + col + 8);
            let sums = horizontal_sums_ab(pairs, a, b, &weights);
            a = b;
            let intermediate = round(sums, 4, 3);
            let values = if put {
                round(intermediate, 8, 4)
            } else {
                intermediate
            };
            emit(simd, sink, block.w, row, col, values);
        }
    }
}

fn vertical_strip<S: Simd>(
    simd: S,
    pairs: usize,
    h: usize,
    weights: &[i16x8<S>; 8],
    (bias, shift): (i32, u32),
    mut load_row: impl FnMut(usize) -> i16x8<S>,
    mut on_row: impl FnMut(usize, (i32x4<S>, i32x4<S>)),
) {
    let taps = 2 * pairs;
    let mut r: [i16x8<S>; 7] = core::array::from_fn(|t| {
        if t + 1 < taps {
            load_row(t)
        } else {
            i16x8::splat(simd, 0)
        }
    });
    for row in 0..h {
        let next = load_row(row + taps - 1);
        let sums = tap_sums(pairs, weights, |t| if t + 1 == taps { next } else { r[t] });
        on_row(row, round(sums, bias, shift));
        for t in 0..taps - 2 {
            r[t] = r[t + 1];
        }
        r[taps - 2] = next;
    }
}

fn vertical<S: Simd>(simd: S, block: &RawBlock<'_>, taps: &Taps, sink: &mut Sink<'_>) {
    let pairs = taps.count.clamp(1, 4);
    let weights = weights(simd, taps);
    let round_cfg = if sink.is_put() { (64, 7) } else { (4, 3) };
    for col in (0..block.w).step_by(8) {
        vertical_strip(
            simd,
            pairs,
            block.h,
            &weights,
            round_cfg,
            |row| block.source.lanes(simd, block.start(row) + col),
            |row, values| emit(simd, sink, block.w, row, col, values),
        );
    }
}

fn stage_rows<S: Simd>(simd: S, block: &RawBlock<'_>, taps: &Taps, rows: usize, stage: &mut [i16]) {
    let pairs = taps.count.clamp(1, 4);
    let weights = weights(simd, taps);
    if block.w <= 4 {
        for r in (0..rows).step_by(2) {
            let sums = |row: usize| {
                (horizontal_sums4(simd, pairs, block.source, block.start(row), &weights) + 4) >> 3
            };
            let (sum0, sum1) = (sums(r), sums((r + 1).min(rows - 1)));
            if let Some(slot) = stage
                .get_mut(r * 4..)
                .and_then(<[i16]>::first_chunk_mut::<8>)
            {
                sum0.narrow(sum1).store_array(slot);
            }
        }
        return;
    }
    for row in 0..rows {
        let row_start = block.start(row);
        let mut a = block.source.lanes(simd, row_start);
        for col in (0..block.w).step_by(8) {
            let b = block.source.lanes(simd, row_start + col + 8);
            let (low, high) = round(horizontal_sums_ab(pairs, a, b, &weights), 4, 3);
            a = b;
            let at = (col / 8 * rows + row) * 8;
            if let Some(slot) = stage.get_mut(at..).and_then(<[i16]>::first_chunk_mut::<8>) {
                low.narrow(high).store_array(slot);
            }
        }
    }
}

fn filter_stage<S: Simd>(
    simd: S,
    w: usize,
    h: usize,
    taps: &Taps,
    stage: &[i16],
    sink: &mut Sink<'_>,
) {
    let pairs = taps.count.clamp(1, 4);
    let weights = weights(simd, taps);
    let (bias, shift) = if sink.is_put() {
        (1 << 10, 11)
    } else {
        (1 << 6, 7)
    };
    let load_stage = |at: usize| match stage.get(at..).and_then(<[i16]>::first_chunk::<8>) {
        Some(lanes) => i16x8::load_array_ref(simd, lanes),
        None => i16x8::splat(simd, 0),
    };
    if w <= 4 {
        let mut e: [i16x8<S>; 4] = core::array::from_fn(|k| {
            if k < pairs {
                load_stage(k * 8)
            } else {
                i16x8::splat(simd, 0)
            }
        });
        for row in (0..h).step_by(2) {
            let next = load_stage((row + 2 * pairs) * 4);
            let adj = |k: usize| {
                let hi = if k + 1 == pairs { next } else { e[k + 1] };
                e[k].slide::<4>(hi)
            };
            let sums = tap_sums(pairs, &weights, |t| match t {
                0 => e[0],
                1 => adj(0),
                2 => e[1],
                3 => adj(1),
                4 => e[2],
                5 => adj(2),
                6 => e[3],
                _ => adj(3),
            });
            let (low, high) = round(sums, bias, shift);
            emit4(simd, sink, w, row, low);
            if row + 1 < h {
                emit4(simd, sink, w, row + 1, high);
            }
            for k in 0..pairs - 1 {
                e[k] = e[k + 1];
            }
            e[pairs - 1] = next;
        }
        return;
    }
    let rows = h + 2 * pairs - 1;
    for col in (0..w).step_by(8) {
        let strip_base = col / 8 * rows * 8;
        vertical_strip(
            simd,
            pairs,
            h,
            &weights,
            (bias, shift),
            |row| load_stage(strip_base + row * 8),
            |row, values| emit(simd, sink, w, row, col, values),
        );
    }
}

fn load4_pred0<S: Simd, P: Copy + Into<i32>>(simd: S, pred0: &[P], at: usize) -> i32x4<S> {
    if let Some(lanes) = pred0.get(at..).and_then(<[P]>::first_chunk::<4>) {
        return i32x4::from_slice(simd, &lanes.map(Into::into));
    }
    let tail = pred0.get(at..).unwrap_or(&[]);
    let get = |i: usize| tail.get(i).map_or(0, |&value| value.into());
    i32x4::load_array_ref(simd, &[get(0), get(1), get(2), get(3)])
}

#[inline]
fn emit4<S: Simd>(simd: S, sink: &mut Sink<'_>, w: usize, row: usize, low: i32x4<S>) {
    emit(simd, sink, w, row, 0, (low, low));
}

fn blend_pair<S: Simd, P: Copy + Into<i32>>(
    simd: S,
    pred0: &[P],
    at: usize,
    (low, high): (i32x4<S>, i32x4<S>),
    forward: i32,
) -> (i32x4<S>, i32x4<S>) {
    let blend = |a: i32x4<S>, b: i32x4<S>| {
        if forward == 8 {
            (a + b + 16) >> 5
        } else {
            (a * forward + b * (16 - forward) + 128) >> 8
        }
    };
    (
        blend(load4_pred0(simd, pred0, at), low),
        blend(load4_pred0(simd, pred0, at + 4), high),
    )
}

fn emit<S: Simd>(
    simd: S,
    sink: &mut Sink<'_>,
    w: usize,
    row: usize,
    col: usize,
    (low, high): (i32x4<S>, i32x4<S>),
) {
    let count = (w - col).min(8);
    let clip = |a: i32x4<S>, b: i32x4<S>, max: i32| {
        a.max(0)
            .min(max)
            .narrow(b.max(0).min(max))
            .bitcast::<u16x8<S>>()
    };
    let at = row * w + col;
    let put_u8 = |output: &mut [u8], stride: usize, (a, b): (i32x4<S>, i32x4<S>)| {
        store(
            output,
            row * stride + col,
            count,
            clip(a, b, 255).to_array().map(|v| v as u8),
        );
    };
    let pair_i32 = || {
        let (lo, hi) = (low.to_array(), high.to_array());
        core::array::from_fn::<i32, 8, _>(|i| if i < 4 { lo[i] } else { hi[i - 4] })
    };
    match sink {
        Sink::Put { output, stride } => put_u8(output, *stride, (low, high)),
        Sink::PutWide {
            output,
            stride,
            max,
        } => {
            store_wide(
                output,
                row * *stride + col,
                count,
                clip(low, high, i32::from(*max)),
            );
        }
        Sink::Prep { output, stride } => store(output, row * *stride + col, count, pair_i32()),
        Sink::PrepNarrow { output, stride } => {
            store(
                output,
                row * *stride + col,
                count,
                pair_i32().map(|v| v as i16),
            );
        }
        Sink::AverageNarrow {
            pred0,
            forward,
            output,
            stride,
        } => {
            put_u8(
                output,
                *stride,
                blend_pair(simd, pred0, at, (low, high), *forward),
            );
        }
        Sink::Average {
            pred0,
            forward,
            output,
            stride,
        } => {
            put_u8(
                output,
                *stride,
                blend_pair(simd, pred0, at, (low, high), *forward),
            );
        }
        Sink::AverageWide {
            pred0,
            forward,
            output,
            stride,
            max,
        } => {
            let (a, b) = blend_pair(simd, pred0, at, (low, high), *forward);
            store_wide(
                output,
                row * *stride + col,
                count,
                clip(a, b, i32::from(*max)),
            );
        }
    }
}

fn store_wide<S: Simd>(output: &mut [u16], at: usize, count: usize, lanes: u16x8<S>) {
    match output.get_mut(at..).and_then(<[u16]>::first_chunk_mut::<8>) {
        Some(slot) if count == 8 => lanes.store_array(slot),
        _ => store(output, at, count, lanes.to_array()),
    }
}

fn put_chunk<T: Copy, const N: usize>(dst: &mut [T], lanes: &[T; 8]) {
    if let (Some(slot), Some(src)) = (dst.first_chunk_mut::<N>(), lanes.first_chunk::<N>()) {
        *slot = *src;
    }
}

fn store<T: Copy>(output: &mut [T], at: usize, count: usize, lanes: [T; 8]) {
    let Some(dst) = output.get_mut(at..) else {
        return;
    };
    match count {
        8 => put_chunk::<T, 8>(dst, &lanes),
        4 => put_chunk::<T, 4>(dst, &lanes),
        2 => put_chunk::<T, 2>(dst, &lanes),
        _ => dst
            .iter_mut()
            .zip(&lanes[..count.min(8)])
            .for_each(|(d, &s)| *d = s),
    }
}
