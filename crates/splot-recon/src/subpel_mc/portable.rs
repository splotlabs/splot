// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Scaled and unscaled § 7.13.3.18 convolution for every sample type and block width.

mod strips;

use super::block::{Block, Sink, Taps};
use super::{
    INTER_ROUND0, NUM_PHASES, NUM_TAPS, SCALE_SUBPEL_BITS, SUBPEL_FILTERS, SUBPEL_MASK,
    SubpelPredictParams, scaled_position,
};
use crate::PlaneSlice;
use fearless_simd::{Simd, i16x8, i16x16, i32x4, i32x8, prelude::*, u8x16, u16x8, u16x16};
use strips::Strip;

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

    #[inline(always)]
    fn lanes<S: Simd>(self, simd: S, at: usize) -> i16x8<S> {
        let z = || i16x8::splat(simd, 0);
        match self {
            Self::U8(s) => s
                .get(at..)
                .and_then(<[u8]>::first_chunk::<16>)
                .map_or_else(z, |b| u8x16::load_array_ref(simd, b).widen().0.bitcast()),
            Self::U16(s) => s
                .get(at..)
                .and_then(<[u16]>::first_chunk::<8>)
                .map_or_else(z, |v| u16x8::load_array_ref(simd, v).bitcast()),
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
    let (w, mut pred0) = (blocks[0].w, [0i32; 64]);
    run(
        simd,
        blocks[0],
        &mut Sink::Prep {
            output: &mut pred0,
            stride: w,
            max,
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
        let (w, h, max_v) = (blocks[0].w, blocks[0].h, u16x8::splat(simd, max));
        let (f_v, b_v, max_i32) = (
            i16x8::splat(simd, forward as i16),
            i16x8::splat(simd, (16 - forward) as i16),
            i32::from(max),
        );
        let blend = |a: i16x8<S>, b: i16x8<S>| -> u16x8<S> {
            splot_core::in_scope!(simd, {
                if forward == 8 {
                    let (au, bu) = (a.bitcast::<u16x8<S>>(), b.bitcast::<u16x8<S>>());
                    return ((au | bu) - ((au ^ bu) >> 1)).min(max_v);
                }
                let ((a0, a1), (b0, b1)) = (a.widening_mul(f_v), b.widening_mul(b_v));
                ((a0 + b0 + 8) >> 4)
                    .clamp(0, max_i32)
                    .narrow(((a1 + b1 + 8) >> 4).clamp(0, max_i32))
                    .bitcast()
            })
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
                    blend(
                        u16x8::load_array_ref(simd, a).bitcast(),
                        u16x8::load_array_ref(simd, b).bitcast(),
                    )
                    .store_array(slot);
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
                let bias = if matches!(block.source, Src::U16(_)) {
                    super::COMPOUND_BIAS_10BIT
                } else {
                    0
                };
                stage_rows(simd, block, h_taps, rows, stage);
                filter_stage(simd, block.w, block.h, v_taps, bias, stage, sink);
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
    rows * w + 8 + SCALED_LINE + 16
}

#[cfg(target_arch = "x86_64")]
fn direct_output<'a>(sink: &'a mut Sink<'_>) -> Option<Sink<'a>> {
    Some(match sink {
        Sink::Put { output, stride } => Sink::Put {
            output,
            stride: *stride,
        },
        Sink::PutWide {
            output,
            stride,
            max,
        } => Sink::PutWide {
            output,
            stride: *stride,
            max: *max,
        },
        _ => return None,
    })
}

pub(super) fn scaled<T: crate::ReconSample>(
    backend: splot_core::simd::SimdBackend,
    reference: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
    sink: &mut Sink<'_>,
    (stage, rows): (&mut [i16], usize),
) {
    let (src, stride) = (Src::of(reference.samples()), reference.stride_samples());
    #[cfg(target_arch = "x86_64")]
    if let Some(token) = backend.avx512_token()
        && params.w >= 16
        && let Some(mut out) = direct_output(sink)
    {
        let sink = &mut out;
        if params.w == 16 {
            return token.vectorize(
                #[inline(always)]
                || scaled_with::<_, 1>(token, (src, stride), params, sink, (stage, rows)),
            );
        }
        if params.w <= 32 {
            return token.vectorize(
                #[inline(always)]
                || scaled_with::<_, 2>(token, (src, stride), params, sink, (stage, rows)),
            );
        }
        return token.vectorize(
            #[inline(always)]
            || {
                scaled_with::<_, { super::MAX_BLOCK_DIM / 16 }>(
                    token,
                    (src, stride),
                    params,
                    sink,
                    (stage, rows),
                );
            },
        );
    }
    splot_core::with_simd!(backend, simd => {
        scaled_with::<_, 0>(simd, (src, stride), params, sink, (stage, rows));
    });
}

#[inline(always)]
fn scaled_with<S: Simd, const STRIPS: usize>(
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
        let w = if STRIPS == 1 { 16 } else { w };
        if w > super::MAX_BLOCK_DIM {
            return;
        }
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
        let inner_col = first_column.clamp(first_x, last_x) as usize;
        let left = (first_x - first_column).clamp(0, span);
        let right = (last_x + 1 - first_column).clamp(left, span);
        let (Ok(span), Ok(left), Ok(right)) = (
            usize::try_from(span),
            usize::try_from(left),
            usize::try_from(right),
        ) else {
            return;
        };
        let Some(line) = line.first_chunk_mut::<{ SCALED_LINE + 16 }>() else {
            return;
        };
        if span > SCALED_LINE {
            return;
        }
        let load = |lanes: &[i16], at: usize| i16x8::from_slice(simd, &lanes[at..at + 8]);
        let fold =
            |a: i32x4<S>, b: i32x4<S>| simd.unzip_low_i32x4(a, b) + simd.unzip_high_i32x4(a, b);
        let mut col_plan = [0u16; super::MAX_BLOCK_DIM];
        let wide = if STRIPS > 0 {
            Some(Strip::plan::<STRIPS>(simd, params, w))
        } else {
            let fraction = start_x & ((1 << SCALE_SUBPEL_BITS) - 1);
            let mut positions =
                i32x8::load_array(simd, [0, 1, 2, 3, 4, 5, 6, 7]) * step_x + fraction;
            for group in col_plan
                .as_chunks_mut::<8>()
                .0
                .iter_mut()
                .take(w.div_ceil(8))
            {
                let (lo, hi) = simd.split_i32x8(positions >> 6);
                let p = lo.narrow(hi).bitcast::<u16x8<S>>();
                ((p >> 4) | (p << 12)).store_array(group);
                positions += 8 * step_x;
            }
            None
        };
        let width = if STRIPS > 0 { w } else { w.next_multiple_of(4) };
        let plan = col_plan[..width].as_chunks::<4>().0;
        let mut previous = None;
        for r in 0..rows {
            let ref_row = ((start_y >> SCALE_SUBPEL_BITS) + r as i32 - 3).clamp(first_y, last_y);
            if previous == Some(ref_row) {
                let at = r * w;
                stage.copy_within(at - w..at, at); // splot-copy-ok: reuse an already filtered edge row
                continue;
            }
            previous = Some(ref_row);
            let Ok(row_base) = usize::try_from(ref_row).map(|row| row * ref_stride) else {
                return;
            };
            let edge = |col: i32| {
                usize::try_from(col)
                    .ok()
                    .map_or(0, |col| ref_samples.sample_i16(row_base + col))
            };
            line[..left].fill(edge(first_x));
            if left < right
                && !widen_src_to_i16(
                    simd,
                    ref_samples,
                    row_base + inner_col,
                    right - left,
                    &mut line[left..],
                )
            {
                return;
            }
            line[right..span].fill(edge(last_x));
            let output = &mut stage[r * w..r * w + width];
            if let Some(groups) = &wide {
                for (i, g) in groups.iter().take(w.div_ceil(16)).enumerate() {
                    let col = (16 * i).min(w - 16);
                    g.horizontal(simd, line, &mut output[col..col + 16]);
                }
                continue;
            }
            let out = output.as_chunks_mut::<4>().0;
            for (slot, cols) in out.iter_mut().zip(plan) {
                let dot = |lane: usize| {
                    const SOURCE_COLUMNS: usize = 2 * super::MAX_BLOCK_DIM;
                    const { assert!(SOURCE_COLUMNS.is_power_of_two()) };
                    let phase_column = cols[lane];
                    let at = usize::from(phase_column) & (SOURCE_COLUMNS - 1);
                    simd.pairwise_dot_product_i16x8(
                        load(line, at),
                        i16x8::load_array_ref(simd, &h_taps[usize::from(phase_column >> 12)]),
                    )
                };
                let sums = (fold(fold(dot(0), dot(1)), fold(dot(2), dot(3)))
                    + (1 << (INTER_ROUND0 - 1)))
                    >> INTER_ROUND0;
                *slot = sums.narrow(sums).as_array().as_chunks().0[0];
            }
        }
        let round1 = sink.inter_round1();
        let bias = if matches!(ref_samples, Src::U16(_)) {
            super::COMPOUND_BIAS_10BIT
        } else {
            0
        };
        for r in 0..h {
            let p = scaled_position(start_y & ((1 << SCALE_SUBPEL_BITS) - 1), step_y, r);
            let taps = &v_taps[((p >> 6) & SUBPEL_MASK) as usize];
            if STRIPS > 0 {
                let base = (p >> SCALE_SUBPEL_BITS) as usize;
                Strip::vertical(simd, stage, sink, (r, w, base), taps);
                continue;
            }
            let weights = i16x8::load_array_ref(simd, taps)
                .bitcast::<i32x4<S>>()
                .to_array()
                .map(|pair| i32x8::splat(simd, pair).bitcast::<i16x16<S>>());
            let base = (p >> SCALE_SUBPEL_BITS) as usize;
            let tap_rows = &stage[base * w..(base + 8) * w + 8];
            let lines = [0, 1, 2, 3, 4, 5, 6, 7].map(|i| {
                let off = i * w;
                &tap_rows[off..off + w + 8]
            });
            for col in (0..w).step_by(8).map(|p| p.min(w.saturating_sub(8))) {
                let pair = {
                    #[inline(always)]
                    |i: usize| {
                        let (a, b) = (load(lines[2 * i], col), load(lines[2 * i + 1], col));
                        let samples = simd.zip_low_i16x8(a, b).combine(simd.zip_high_i16x8(a, b));
                        simd.pairwise_dot_product_i16x16(samples, weights[i])
                    }
                };
                let sum = (pair(0) + pair(1)) + (pair(2) + pair(3));
                let values = (sum + (1 << (round1 - 1))) >> round1;
                let trim = |m| {
                    let (lo, hi) = simd.split_i32x8(values.clamp(0, m));
                    lo.narrow(hi).bitcast::<u16x8<S>>()
                };
                match sink {
                    Sink::Put { output, stride } => {
                        let lanes = trim(255);
                        let bytes = lanes.narrow(lanes);
                        store(
                            output,
                            r * *stride + col,
                            w.min(8),
                            bytes.as_array().as_chunks().0[0],
                        );
                    }
                    Sink::PutWide {
                        output,
                        stride,
                        max,
                    } => {
                        store_wide(output, r * *stride + col, w.min(8), trim(i32::from(*max)));
                    }
                    _ => emit(simd, sink, w, r, col, simd.split_i32x8(values), bias),
                }
            }
        }
    });
}

#[inline(always)]
fn widen_src_to_i16<S: Simd>(
    simd: S,
    src: Src<'_>,
    start: usize,
    n: usize,
    dst: &mut [i16],
) -> bool {
    #[inline(always)]
    fn widen<S: Simd, T: Copy + Default>(
        src: &[T],
        start: usize,
        n: usize,
        dst: &mut [i16],
        load: impl Fn(&[T; 16]) -> i16x16<S>,
    ) -> bool {
        let Some(src) = src.get(start..).filter(|s| s.len() >= n) else {
            return false;
        };
        let (chunks, tail) = src.as_chunks::<16>();
        let (out, _) = dst.as_chunks_mut::<16>();
        let count = n.div_ceil(16);
        for (v, slot) in chunks.iter().zip(out.iter_mut()).take(count) {
            load(v).store_array(slot);
        }
        if chunks.len() < count {
            let mut last = [T::default(); 16];
            last[..tail.len()].copy_from_slice(tail); // splot-copy-ok: pad one short load at the frame edge
            load(&last).store_array(&mut out[chunks.len()]);
        }
        true
    }
    match src {
        Src::U8(s) => widen(
            s,
            start,
            n,
            dst,
            #[inline(always)]
            |v| {
                let (lo, hi) = u8x16::load_array_ref(simd, v).widen();
                lo.combine(hi).bitcast()
            },
        ),
        Src::U16(s) => widen(
            s,
            start,
            n,
            dst,
            #[inline(always)]
            |v| u16x16::load_array_ref(simd, v).bitcast(),
        ),
    }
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

#[inline(always)]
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

#[inline(always)]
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

#[inline(always)]
fn horizontal_sums_ab<S: Simd>(
    pairs: usize,
    a: i16x8<S>,
    b: i16x8<S>,
    weights: &[i16x8<S>; 8],
) -> (i32x4<S>, i32x4<S>) {
    tap_sums(pairs, weights, |t| slide_ab(a, b, t))
}

#[inline(always)]
fn round<S: Simd>(
    (low, high): (i32x4<S>, i32x4<S>),
    bias: i32,
    shift: u32,
) -> (i32x4<S>, i32x4<S>) {
    ((low + bias) >> shift, (high + bias) >> shift)
}

fn copy<S: Simd>(simd: S, block: &RawBlock<'_>, sink: &mut Sink<'_>) {
    splot_core::in_scope!(simd, {
        let (w, h) = (block.w, block.h);
        if let Sink::PutWide {
            output,
            stride,
            max,
        } = sink
        {
            let (stride, max_v) = (*stride, u16x8::splat(simd, *max));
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
        let (shift, bias) = if sink.is_put() {
            (0, 0)
        } else {
            (
                4,
                if matches!(block.source, Src::U16(_)) {
                    super::COMPOUND_BIAS_10BIT
                } else {
                    0
                },
            )
        };
        for row in 0..h {
            let row_start = block.start(row);
            for col in (0..w).step_by(8) {
                let (low, high) = block.source.lanes(simd, row_start + col).widen();
                emit(simd, sink, w, row, col, (low << shift, high << shift), bias);
            }
        }
    });
}

fn horizontal<S: Simd>(simd: S, block: &RawBlock<'_>, taps: &Taps, sink: &mut Sink<'_>) {
    splot_core::in_scope!(simd, {
        let pairs = taps.count.clamp(1, 4);
        let weights = weights(simd, taps);
        let put = sink.is_put();
        let bias = if matches!(block.source, Src::U16(_)) {
            super::COMPOUND_BIAS_10BIT
        } else {
            0
        };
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
                emit(simd, sink, block.w, row, col, values, bias);
            }
        }
    });
}

#[inline(always)]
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
    splot_core::in_scope!(simd, {
        let pairs = taps.count.clamp(1, 4);
        let weights = weights(simd, taps);
        let round_cfg = if sink.is_put() { (64, 7) } else { (4, 3) };
        let bias = if matches!(block.source, Src::U16(_)) {
            super::COMPOUND_BIAS_10BIT
        } else {
            0
        };
        for col in (0..block.w).step_by(8) {
            vertical_strip(
                simd,
                pairs,
                block.h,
                &weights,
                round_cfg,
                |row| block.source.lanes(simd, block.start(row) + col),
                |row, values| emit(simd, sink, block.w, row, col, values, bias),
            );
        }
    });
}

fn stage_rows<S: Simd>(simd: S, block: &RawBlock<'_>, taps: &Taps, rows: usize, stage: &mut [i16]) {
    splot_core::in_scope!(simd, {
        let pairs = taps.count.clamp(1, 4);
        let weights = weights(simd, taps);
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
    });
}

fn filter_stage<S: Simd>(
    simd: S,
    w: usize,
    h: usize,
    taps: &Taps,
    bias_out: i32,
    stage: &[i16],
    sink: &mut Sink<'_>,
) {
    splot_core::in_scope!(simd, {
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
                |row, values| emit(simd, sink, w, row, col, values, bias_out),
            );
        }
    });
}

#[inline(always)]
fn pred_lanes<T: Copy + Default>(pred: &[T], at: usize) -> [T; 8] {
    let tail = pred.get(at..).unwrap_or_default();
    if let Some(full) = tail.first_chunk() {
        return *full;
    }
    let mut lanes = [T::default(); 8];
    lanes[..tail.len()].copy_from_slice(tail); // splot-copy-ok: pad a short predictor at the last strip
    lanes
}

#[inline(always)]
fn blend_pair<S: Simd>(
    (p0, p1): (i32x4<S>, i32x4<S>),
    (low, high): (i32x4<S>, i32x4<S>),
    forward: i32,
    bias: i32,
) -> (i32x4<S>, i32x4<S>) {
    let blend = |a: i32x4<S>, b: i32x4<S>| {
        let a = a + bias;
        if forward == 8 {
            (a + b + 16) >> 5
        } else {
            (a * forward + b * (16 - forward) + 128) >> 8
        }
    };
    (blend(p0, low), blend(p1, high))
}

fn emit<S: Simd>(
    simd: S,
    sink: &mut Sink<'_>,
    w: usize,
    row: usize,
    col: usize,
    (low, high): (i32x4<S>, i32x4<S>),
    bias: i32,
) {
    splot_core::in_scope!(simd, {
        let (count, at) = ((w - col).min(8), row * w + col);
        let clip = |a: i32x4<S>, b: i32x4<S>, m: i32| {
            a.clamp(0, m).narrow(b.clamp(0, m)).bitcast::<u16x8<S>>()
        };
        let put_u8 = |output: &mut [u8], stride: usize, (a, b)| {
            let lanes = clip(a, b, 255);
            let bytes = lanes.narrow(lanes);
            store(
                output,
                row * stride + col,
                count,
                bytes.as_array().as_chunks().0[0],
            );
        };

        let pair = || low.combine(high).to_array();
        let narrow = |pred: &[i16]| i16x8::load_array(simd, pred_lanes(pred, at)).widen();
        let wide = |pred: &[i32]| simd.split_i32x8(i32x8::load_array(simd, pred_lanes(pred, at)));
        match sink {
            Sink::Put { output, stride } => put_u8(output, *stride, (low, high)),
            Sink::PutWide {
                output,
                stride,
                max,
            } => store_wide(
                output,
                row * *stride + col,
                count,
                clip(low, high, i32::from(*max)),
            ),
            Sink::Prep { output, stride, .. } => store(output, row * *stride + col, count, pair()),
            Sink::PrepNarrow { output, stride } => {
                let b = i32x4::splat(simd, bias);
                store(
                    output,
                    row * *stride + col,
                    count,
                    (low - b).narrow(high - b).to_array(),
                );
            }
            Sink::AverageNarrow {
                pred0,
                forward,
                output,
                stride,
            } => put_u8(
                output,
                *stride,
                blend_pair(narrow(pred0), (low, high), *forward, 0),
            ),
            Sink::Average {
                pred0,
                forward,
                output,
                stride,
            } => put_u8(
                output,
                *stride,
                blend_pair(wide(pred0), (low, high), *forward, 0),
            ),
            Sink::AverageWide {
                pred0,
                forward,
                output,
                stride,
                max,
            } => {
                let (a, b) = blend_pair(wide(pred0), (low, high), *forward, 0);
                store_wide(
                    output,
                    row * *stride + col,
                    count,
                    clip(a, b, i32::from(*max)),
                );
            }
            Sink::AverageWideNarrow {
                pred0,
                forward,
                output,
                stride,
                max,
            } => {
                let (a, b) = blend_pair(
                    narrow(pred0),
                    (low, high),
                    *forward,
                    super::COMPOUND_BIAS_10BIT,
                );
                store_wide(
                    output,
                    row * *stride + col,
                    count,
                    clip(a, b, i32::from(*max)),
                );
            }
        }
    });
}

#[inline(always)]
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
        1 => put_chunk::<T, 1>(dst, &lanes),
        _ => {
            let n = count.min(8).min(dst.len());
            dst[..n].copy_from_slice(&lanes[..n]); // splot-copy-ok: write the live lanes of a partial strip
        }
    }
}
