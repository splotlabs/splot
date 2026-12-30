// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Batched AV2 § 7.17.7 deblocking of runs of four-line edge segments (`docs/spec/av2/1.0.0/07-decoding-process.md#s-7-17-7`).

use fearless_simd::{Bytes, Simd, SimdBase, i16x8, i16x16, u8x16, u16x8, u16x16, u64x4};
use splot_core::simd::SimdBackend;
use splot_core::tables::conversion::{Q_FIRST, Q_THRESH_MULTS, W_MULT};

use crate::error::{bounds_err, stride_err};
use crate::intra_dc_math::validate_sample_type;
use crate::{BitDepth, ReconSample, Result};

const LINES: usize = 4;
const SEGMENTS: usize = 4;
const LANES: usize = LINES * SEGMENTS;
const REACH: usize = 8;
const ROWS: usize = 2 * REACH;

const WIDTHS: [usize; 7] = [0, 1, 2, 3, 4, 6, 8];

#[cfg(target_arch = "x86_64")]
const RAMP: [[i16; 8]; REACH] = {
    let mut table = [[0; 8]; REACH];
    let mut j = 0;
    while j < REACH {
        let mut index = 1;
        while index < WIDTHS.len() {
            let width = WIDTHS[index];
            if j < width {
                table[j][index] = (W_MULT[width - 1] * (width - j) as i32 * 64) as i16;
            }
            index += 1;
        }
        j += 1;
    }
    table
};

const CLAMP: [i16; 8] = {
    let mut table = [0; 8];
    let mut index = 1;
    while index < WIDTHS.len() {
        table[index] = Q_THRESH_MULTS[WIDTHS[index] - 1] as i16;
        index += 1;
    }
    table
};

const MAX_Q_THR: i32 = 700;
const MAX_SIDE: i32 = 4095;

/// One four-line edge segment's § 7.17.7 inputs, packed for the batched kernels: `qThr`, `sideThr`, `maxWidthPos`, `maxWidthNeg` and the two lossless flags.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DeblockEdge(u64);

impl DeblockEdge {
    /// The edge § 7.17.2 does not filter.
    pub const NONE: Self = Self(0);

    /// Packs one edge's inputs, or `None` when they are outside what § 7.17 derives: `maxWidthPos` in `{1, 3, 4, 6, 8}`, `maxWidthNeg` in `{1, 2, 3, 4, 6, 8}` and at most `maxWidthPos`, and non-negative thresholds within the kernels' 16-bit range.
    pub const fn new(
        q_thr: i32,
        side: i32,
        max_width_neg: usize,
        max_width_pos: usize,
        prev_lossless: bool,
        curr_lossless: bool,
    ) -> Option<Self> {
        let pos_ok = matches!(max_width_pos, 1 | 3 | 4 | 6 | 8);
        let neg_ok = matches!(max_width_neg, 1 | 2 | 3 | 4 | 6 | 8);
        if !pos_ok || !neg_ok || max_width_neg > max_width_pos {
            return None;
        }
        if q_thr < 0 || side < 0 || q_thr > MAX_Q_THR || side > MAX_SIDE {
            return None;
        }
        if q_thr == 0 || side == 0 {
            return Some(Self::NONE);
        }
        let flags = prev_lossless as u64 | (curr_lossless as u64) << 1;
        Some(Self(
            q_thr as u64
                | (side as u64) << 16
                | (max_width_pos as u64) << 32
                | (max_width_neg as u64) << 40
                | flags << 48,
        ))
    }

    /// Writes to `out` the sixteen edges whose `qThr`, `sideThr`, `maxWidthPos | maxWidthNeg << 8` and lossless flags (`prev | curr << 1`) are the lanes of `words`, the thresholds capped at the largest values `DeblockEdge::new` accepts and the widths taken as § 7.17.3 gives them.
    #[inline]
    pub fn from_words<S: Simd>(simd: S, words: [u16x16<S>; 4], out: &mut [Self; 16]) {
        splot_core::in_scope!(simd, {
            let [q_thr, side, widths, flags] = words;
            let q_thr = q_thr.min(u16x16::splat(simd, MAX_Q_THR as u16));
            let side = side.min(u16x16::splat(simd, MAX_SIDE as u16));
            let (low, low_high) = simd.interleave_u16x16(q_thr, side);
            let (high, high_high) = simd.interleave_u16x16(widths, flags & 3);
            let edges = {
                #[inline(always)]
                |low: u16x16<S>, high: u16x16<S>| {
                    let (first, second) = simd.interleave_u32x8(low.bitcast(), high.bitcast());
                    (
                        first.bitcast::<u64x4<S>>().to_array(),
                        second.bitcast::<u64x4<S>>().to_array(),
                    )
                }
            };
            let (a, b) = edges(low, high);
            let (c, d) = edges(low_high, high_high);
            for (out, quad) in out.chunks_exact_mut(4).zip([a, b, c, d]) {
                for (out, edge) in out.iter_mut().zip(quad) {
                    *out = Self(edge);
                }
            }
        });
    }

    crate::pub_getters! {
        "Whether the edge filters nothing." const fn is_none(self) -> bool => self.0 == 0;
        "The § 7.17.5 `qThr`." const fn q_thr(self) -> i16 => self.0 as u16 as i16;
        "The § 7.17.5 `sideThr`." const fn side(self) -> i16 => (self.0 >> 16) as u16 as i16;
        "The § 7.17.3 `maxWidthPos` (0 for `DeblockEdge::NONE`)." const fn max_width_pos(self) -> usize => (self.0 >> 32) as u8 as usize;
        "The § 7.17.3 `maxWidthNeg` (0 for `DeblockEdge::NONE`)." const fn max_width_neg(self) -> usize => (self.0 >> 40) as u8 as usize;
        "Whether the previous-side samples are lossless." const fn prev_lossless(self) -> bool => self.0 >> 48 & 1 != 0;
        "Whether the current-side samples are lossless." const fn curr_lossless(self) -> bool => self.0 >> 49 & 1 != 0;
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn chunk_reach(edges: &[DeblockEdge]) -> usize {
    let widest = edges
        .iter()
        .fold(0, |widest, edge| widest.max(edge.max_width_pos()));
    match widest {
        0 => 0,
        1 => 3,
        2..=4 => 5,
        _ => REACH,
    }
}

#[cfg(target_arch = "x86_64")]
const fn chunk_writes(reach: usize) -> usize {
    match reach {
        3 => 1,
        5 => 4,
        _ => REACH,
    }
}

/// Filters the vertical edges (§ 7.17.1 pass 0) of `edges.len()` segments stacked down one column using caller-selected `backend`.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn deblock_vertical_edges_with<T: ReconSample>(
    backend: SimdBackend,
    samples: &mut [T],
    stride: usize,
    first: usize,
    edges: &[DeblockEdge],
    bit_depth: BitDepth,
) -> Result<()> {
    deblock_vertical_edge_band_with(
        backend,
        samples,
        stride,
        first,
        edges,
        (edges.len(), 1),
        &[true],
        bit_depth,
    )
}

/// Filters a vertical edge band over `live.len()` columns 4 samples apart using caller-selected `backend`.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn deblock_vertical_edge_band_with<T: ReconSample>(
    backend: SimdBackend,
    samples: &mut [T],
    stride: usize,
    first: usize,
    edges: &[DeblockEdge],
    (segments, edge_stride): (usize, usize),
    live: &[bool],
    bit_depth: BitDepth,
) -> Result<()> {
    validate_sample_type::<T>(bit_depth)?;
    if stride < ROWS {
        return Err(stride_err(stride, ROWS));
    }
    let span = LINES
        .saturating_mul(live.len().saturating_sub(1))
        .saturating_add(REACH);
    let column = first % stride;
    let end = segments
        .checked_mul(LINES)
        .and_then(|n| n.checked_sub(1))
        .and_then(|last| last.checked_mul(stride))
        .and_then(|offset| first.checked_add(offset))
        .and_then(|at| at.checked_add(span));
    let last = segments
        .checked_sub(1)
        .and_then(|row| row.checked_mul(edge_stride))
        .and_then(|row| row.checked_add(live.len()));
    let fits = column >= REACH
        && span <= stride - column
        && (segments == 0 || end.is_some_and(|end| end <= samples.len()))
        && (segments <= 1 || edge_stride >= live.len())
        && (segments == 0 || live.is_empty() || last.is_some_and(|last| last <= edges.len()));
    if !fits {
        return Err(bounds_err("DeblockFilterLineTooShort"));
    }
    if segments == 0 {
        return Ok(());
    }
    let max_sample = bit_depth.max_sample() as i16;
    let runs = (edges, segments, if segments == 1 { 0 } else { edge_stride });
    if let Some(samples) = T::u8_slice_mut(samples) {
        #[cfg(target_arch = "x86_64")]
        if let Some(token) = backend.avx2_token() {
            avx2_u8::band(token, samples, stride, first, runs, live);
            return Ok(());
        }
        band::<u8>(backend, samples, stride, first, runs, live, max_sample);
    } else if let Some(samples) = T::u16_slice_mut(samples) {
        #[cfg(target_arch = "x86_64")]
        if let Some(token) = backend.avx2_token() {
            band_words_x86(
                (token, backend.avx512_token()),
                samples,
                stride,
                first,
                runs,
                live,
                max_sample,
            );
            return Ok(());
        }
        band::<u16>(backend, samples, stride, first, runs, live, max_sample);
    } else {
        return Err(bounds_err("DeblockFilterLineTooShort"));
    }
    Ok(())
}

fn band<E: EdgeSample>(
    backend: SimdBackend,
    samples: &mut [E],
    stride: usize,
    first: usize,
    runs: (&[DeblockEdge], usize, usize),
    live: &[bool],
    max_sample: i16,
) {
    splot_core::with_simd!(backend, simd => band_lanes(simd, samples, stride, first, runs, live, max_sample, ramp_step));
}

#[inline]
fn band_lanes<S: Simd, E: EdgeSample>(
    simd: S,
    samples: &mut [E],
    stride: usize,
    first: usize,
    (edges, segments, edge_stride): (&[DeblockEdge], usize, usize),
    live: &[bool],
    max_sample: i16,
    step: impl portable::Step<S>,
) {
    for (column, _) in live.iter().enumerate().filter(|(_, live)| **live) {
        let column_edges = edges.get(column..).unwrap_or_default();
        let first = first + LINES * column;
        let runs = (column_edges, segments, edge_stride);
        run_with_simd::<_, E, true>(simd, samples, stride, first, runs, max_sample, step);
    }
}

/// Filters the horizontal edges (§ 7.17.1 pass 1) of `edges.len()` segments side by side along one row using caller-selected `backend`.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn deblock_horizontal_edges_with<T: ReconSample>(
    backend: SimdBackend,
    samples: &mut [T],
    stride: usize,
    first: usize,
    edges: &[DeblockEdge],
    bit_depth: BitDepth,
) -> Result<()> {
    validate_sample_type::<T>(bit_depth)?;
    let width = edges.len() * LINES;
    if stride < width {
        return Err(stride_err(stride, width));
    }
    let fits = first % stride + width <= stride
        && first >= REACH * stride
        && first + (REACH - 1) * stride + width <= samples.len();
    if !fits {
        return Err(bounds_err("DeblockFilterLineTooShort"));
    }
    let max_sample = bit_depth.max_sample() as i16;
    let runs = (edges, edges.len(), 1);
    if let Some(samples) = T::u8_slice_mut(samples) {
        #[cfg(target_arch = "x86_64")]
        if let Some(token) = backend.avx2_token() {
            avx2_u8::horizontal_run(token, samples, stride, first, edges);
            return Ok(());
        }
        splot_core::with_simd!(backend, simd => {
            run_with_simd::<_, u8, false>(simd, samples, stride, first, runs, max_sample, ramp_step);
        });
    } else if let Some(samples) = T::u16_slice_mut(samples) {
        #[cfg(target_arch = "x86_64")]
        if let Some(token) = backend.avx2_token() {
            let (first, runs) = if edges.len() >= 8
                && let Some(wide) = backend.avx512_token()
            {
                avx512::horizontal(wide, samples, stride, first, edges, max_sample);
                let tail = edges.as_chunks::<8>().1;
                if tail.is_empty() {
                    return Ok(());
                }
                (
                    first + (edges.len() - tail.len()) * LINES,
                    (tail, tail.len(), 1),
                )
            } else {
                (first, runs)
            };
            words_avx2::<false>(token, samples, stride, first, runs, max_sample);
            return Ok(());
        }
        splot_core::with_simd!(backend, simd => {
            run_with_simd::<_, u16, false>(simd, samples, stride, first, runs, max_sample, ramp_step);
        });
    } else {
        return Err(bounds_err("DeblockFilterLineTooShort"));
    }
    Ok(())
}

trait EdgeSample: Copy + Default {
    fn load16<S: Simd>(simd: S, samples: &[Self], at: usize) -> i16x16<S>;
    fn store16<S: Simd>(simd: S, samples: &mut [Self], at: usize, values: i16x16<S>);
    fn load_columns<S: Simd>(
        simd: S,
        samples: &[Self],
        stride: usize,
        lines: &[usize; 8],
        at: usize,
    ) -> [i16x8<S>; 8];
    fn store_columns<S: Simd>(
        simd: S,
        samples: &mut [Self],
        stride: usize,
        lines: &[usize; 8],
        at: usize,
        columns: [i16x8<S>; 8],
    );
}

impl EdgeSample for u8 {
    #[inline(always)]
    fn load16<S: Simd>(simd: S, samples: &[Self], at: usize) -> i16x16<S> {
        let bytes = fearless_simd::u8x16::from_slice(simd, &samples[at..at + LANES]);
        let (low, high) = simd.widen_u8x16(bytes);
        simd.combine_u16x8(low, high).bitcast()
    }

    #[inline(always)]
    fn store16<S: Simd>(simd: S, samples: &mut [Self], at: usize, values: i16x16<S>) {
        let (low, high) = simd.split_u16x16(values.bitcast());
        simd.narrow_u16x8(low, high)
            .store_slice(&mut samples[at..at + LANES]);
    }

    #[inline(always)]
    fn load_columns<S: Simd>(
        simd: S,
        samples: &[Self],
        stride: usize,
        lines: &[usize; 8],
        at: usize,
    ) -> [i16x8<S>; 8] {
        let columns = portable::transpose_bytes(
            simd,
            [
                line_pair(simd, samples, stride, at, [lines[0], lines[2]]),
                line_pair(simd, samples, stride, at, [lines[1], lines[3]]),
                line_pair(simd, samples, stride, at, [lines[4], lines[6]]),
                line_pair(simd, samples, stride, at, [lines[5], lines[7]]),
            ],
        );
        let mut out = [i16x8::splat(simd, 0); 8];
        for (k, bytes) in columns.into_iter().enumerate() {
            let (low, high) = simd.widen_u8x16(bytes);
            (out[2 * k], out[2 * k + 1]) = (low.bitcast(), high.bitcast());
        }
        out
    }

    #[inline(always)]
    fn store_columns<S: Simd>(
        simd: S,
        samples: &mut [Self],
        stride: usize,
        lines: &[usize; 8],
        at: usize,
        columns: [i16x8<S>; 8],
    ) {
        let narrow = |a: i16x8<S>, b: i16x8<S>| simd.narrow_u16x8(a.bitcast(), b.bitcast());
        let [c0, c1, c2, c3, c4, c5, c6, c7] = columns;
        let rows = portable::transpose_bytes(
            simd,
            [
                narrow(c0, c2),
                narrow(c1, c3),
                narrow(c4, c6),
                narrow(c5, c7),
            ],
        );
        for (k, bytes) in rows.into_iter().enumerate() {
            let bytes = bytes.to_array();
            let (a, b) = (lines[2 * k] * stride, lines[2 * k + 1] * stride);
            samples[a..a + ROWS][at..at + 8].copy_from_slice(&bytes[..8]); // splot-copy-ok: a vector half into one line
            samples[b..b + ROWS][at..at + 8].copy_from_slice(&bytes[8..]); // splot-copy-ok: a vector half into one line
        }
    }
}

#[inline(always)]
fn line_pair<S: Simd>(
    simd: S,
    samples: &[u8],
    stride: usize,
    at: usize,
    pair: [usize; 2],
) -> u8x16<S> {
    let mut bytes = [0; LANES];
    for (half, line) in bytes.chunks_exact_mut(8).zip(pair) {
        let line = &samples[line * stride..line * stride + ROWS];
        half.copy_from_slice(&line[at..at + 8]); // splot-copy-ok: one line into a vector half
    }
    u8x16::from_slice(simd, &bytes)
}

impl EdgeSample for u16 {
    #[inline(always)]
    fn load16<S: Simd>(simd: S, samples: &[Self], at: usize) -> i16x16<S> {
        u16x16::from_slice(simd, &samples[at..at + LANES]).bitcast()
    }

    #[inline(always)]
    fn store16<S: Simd>(_simd: S, samples: &mut [Self], at: usize, values: i16x16<S>) {
        values
            .bitcast::<u16x16<S>>()
            .store_slice(&mut samples[at..at + LANES]);
    }

    #[inline(always)]
    fn load_columns<S: Simd>(
        simd: S,
        samples: &[Self],
        stride: usize,
        lines: &[usize; 8],
        at: usize,
    ) -> [i16x8<S>; 8] {
        let mut rows = [i16x8::splat(simd, 0); 8];
        for (row, &line) in rows.iter_mut().zip(lines) {
            let line = &samples[line * stride..line * stride + ROWS];
            *row = u16x8::from_slice(simd, &line[at..at + 8]).bitcast();
        }
        portable::transpose8(simd, rows)
    }

    #[inline(always)]
    fn store_columns<S: Simd>(
        simd: S,
        samples: &mut [Self],
        stride: usize,
        lines: &[usize; 8],
        at: usize,
        columns: [i16x8<S>; 8],
    ) {
        for (values, &line) in portable::transpose8(simd, columns).into_iter().zip(lines) {
            let line = &mut samples[line * stride..line * stride + ROWS];
            values
                .bitcast::<u16x8<S>>()
                .store_slice(&mut line[at..at + 8]);
        }
    }
}

#[inline]
fn run_with_simd<S: Simd, E: EdgeSample, const VERTICAL: bool>(
    simd: S,
    samples: &mut [E],
    stride: usize,
    first: usize,
    runs: (&[DeblockEdge], usize, usize),
    max_sample: i16,
    step: impl portable::Step<S>,
) {
    run_chunks::<E, VERTICAL>(
        samples,
        stride,
        first,
        runs,
        |samples, stride, at, chunk| {
            portable_chunk::<S, E, VERTICAL>(simd, samples, stride, at, chunk, max_sample, step);
        },
    );
}

#[cfg(target_arch = "x86_64")]
fn band_words_x86(
    (token, wide): (fearless_simd::Avx2, Option<fearless_simd::Avx512>),
    samples: &mut [u16],
    stride: usize,
    first: usize,
    (edges, segments, edge_stride): (&[DeblockEdge], usize, usize),
    live: &[bool],
    max_sample: i16,
) {
    for (column, _) in live.iter().enumerate().filter(|(_, live)| **live) {
        let edges = &edges[column..];
        let at = first + LINES * column;
        let done = if segments >= 8
            && let Some(wide) = wide
        {
            avx512::vertical(
                wide,
                samples,
                stride,
                at,
                (edges, segments, edge_stride),
                max_sample,
            )
        } else {
            0
        };
        if done < segments {
            words_avx2::<true>(
                token,
                samples,
                stride,
                at + done * LINES * stride,
                (&edges[done * edge_stride..], segments - done, edge_stride),
                max_sample,
            );
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn words_avx2<const VERTICAL: bool>(
    token: fearless_simd::Avx2,
    samples: &mut [u16],
    stride: usize,
    first: usize,
    runs: (&[DeblockEdge], usize, usize),
    max_sample: i16,
) {
    splot_core::in_scope!(token, {
        run_chunks::<u16, VERTICAL>(
            samples,
            stride,
            first,
            runs,
            |samples, stride, at, chunk| {
                words_chunk_avx2::<VERTICAL>(token, samples, stride, at, chunk, max_sample);
            },
        );
    });
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn words_chunk_avx2<const VERTICAL: bool>(
    token: fearless_simd::Avx2,
    samples: &mut [u16],
    stride: usize,
    at: usize,
    chunk: &[DeblockEdge; SEGMENTS],
    max_sample: i16,
) {
    let packed = chunk.map(|edge| edge.0 as i64);
    avx2::chunk_u16::<VERTICAL>(
        token,
        samples,
        stride,
        at,
        packed,
        chunk_reach(chunk),
        max_sample,
    );
}

#[inline]
fn run_chunks<E: EdgeSample, const VERTICAL: bool>(
    samples: &mut [E],
    stride: usize,
    first: usize,
    (edges, count, edge_stride): (&[DeblockEdge], usize, usize),
    mut filter_chunk: impl FnMut(&mut [E], usize, usize, &[DeblockEdge; SEGMENTS]),
) {
    let edge = |k: usize| edges.get(k * edge_stride).copied().unwrap_or_default();
    let step = if VERTICAL { LANES * stride } else { LANES };
    let chunks = count / SEGMENTS;
    let mut at = first;
    for index in 0..chunks {
        let k = index * SEGMENTS;
        let chunk = if !VERTICAL
            && edge_stride == 1
            && let Some(&chunk) = edges.get(k..).and_then(<[DeblockEdge]>::first_chunk)
        {
            chunk
        } else {
            [edge(k), edge(k + 1), edge(k + 2), edge(k + 3)]
        };
        if chunk.iter().fold(0, |any, edge| any | edge.0) != 0 {
            filter_chunk(samples, stride, at, &chunk);
        }
        at += step;
    }
    let tail = count % SEGMENTS;
    let padded: [DeblockEdge; SEGMENTS] = core::array::from_fn(|lane| {
        if lane < tail {
            edge(chunks * SEGMENTS + lane)
        } else {
            DeblockEdge::NONE
        }
    });
    if padded.iter().all(|edge| edge.is_none()) {
        return;
    }
    let lines = tail * LINES;
    let origin = at;
    let mut window = [E::default(); ROWS * LANES];
    for (line, copy) in window.chunks_exact_mut(ROWS).enumerate() {
        let (start, len) = window_line::<VERTICAL>(origin, stride, line, lines);
        copy[..len].copy_from_slice(&samples[start..start + len]); // splot-copy-ok: stage a partial chunk's window
    }
    let (window_first, window_stride) = if VERTICAL {
        (REACH, ROWS)
    } else {
        (REACH * ROWS, ROWS)
    };
    filter_chunk(&mut window, window_stride, window_first, &padded);
    for (line, copy) in window.chunks_exact(ROWS).enumerate() {
        let (start, len) = window_line::<VERTICAL>(origin, stride, line, lines);
        samples[start..start + len].copy_from_slice(&copy[..len]); // splot-copy-ok: publish a partial chunk's window
    }
}

const fn window_line<const VERTICAL: bool>(
    origin: usize,
    stride: usize,
    line: usize,
    lines: usize,
) -> (usize, usize) {
    if VERTICAL {
        if line < lines {
            (origin - REACH + line * stride, ROWS)
        } else {
            (0, 0)
        }
    } else {
        (origin - REACH * stride + line * stride, lines)
    }
}

#[inline]
fn portable_chunk<S: Simd, E: EdgeSample, const VERTICAL: bool>(
    simd: S,
    samples: &mut [E],
    stride: usize,
    first: usize,
    edges: &[DeblockEdge; SEGMENTS],
    max_sample: i16,
    step: impl portable::Step<S>,
) {
    splot_core::in_scope!(simd, {
        let origin = if VERTICAL {
            first - REACH
        } else {
            first - REACH * stride
        };
        let Ok(stride) = u32::try_from(stride).map(|stride| stride as usize) else {
            return;
        };
        let Some(samples) = samples
            .get_mut(origin..)
            .and_then(|samples| samples.get_mut(..(ROWS - 1) * stride + ROWS))
        else {
            return;
        };
        let chunk = (samples, stride, edges, max_sample, step);
        match edges
            .iter()
            .fold(0, |widest, edge| widest.max(edge.max_width_pos()))
        {
            0 => {}
            1 => portable_class::<S, E, VERTICAL, 1>(simd, chunk),
            3 => portable_class::<S, E, VERTICAL, 3>(simd, chunk),
            4 => portable_class::<S, E, VERTICAL, 4>(simd, chunk),
            6 => portable_class::<S, E, VERTICAL, 6>(simd, chunk),
            _ => portable_class::<S, E, VERTICAL, 8>(simd, chunk),
        }
    });
}

#[inline(always)]
fn portable_class<S: Simd, E: EdgeSample, const VERTICAL: bool, const WIDEST: usize>(
    simd: S,
    (samples, stride, edges, max_sample, step): (
        &mut [E],
        usize,
        &[DeblockEdge; SEGMENTS],
        i16,
        impl portable::Step<S>,
    ),
) {
    use portable::{
        DECISION_LINES, HALF_SEGMENTS, OTHER_LINES, OTHER_SEGMENTS, decide, filter, load_lines,
        still, store_lines,
    };
    let read = (WIDEST.min(7) + 1).max(3);
    let wide = read > REACH / 2;
    let zero = i16x8::splat(simd, 0);
    if VERTICAL {
        let mut rows = [zero; ROWS];
        load_lines(simd, samples, stride, &DECISION_LINES, &mut rows, wide);
        if still(simd, &rows) {
            let mut other = [zero; ROWS];
            load_lines(simd, samples, stride, &OTHER_LINES, &mut other, false);
            if still(simd, &other) {
                return;
            }
        }
        let Some((width, ramp)) = decide(simd, |j| rows[j], edges, WIDEST) else {
            return;
        };
        let narrow = width <= REACH / 2;
        let mut rows = [rows];
        if filter::<S, WIDEST, 1>(simd, &mut rows, [ramp.0], width, max_sample, step) {
            store_lines(
                simd,
                samples,
                stride,
                &DECISION_LINES,
                &rows[0],
                wide && !narrow,
            );
        }
        load_lines(simd, samples, stride, &OTHER_LINES, &mut rows[0], !narrow);
        if filter::<S, WIDEST, 1>(
            simd,
            &mut rows,
            [ramp.spread(simd, &OTHER_SEGMENTS)],
            width,
            max_sample,
            step,
        ) {
            store_lines(simd, samples, stride, &OTHER_LINES, &rows[0], !narrow);
        }
        return;
    }
    let mut halves = [[zero; ROWS]; 2];
    for j in REACH - 2..REACH + 2 {
        (halves[0][j], halves[1][j]) = simd.split_i16x16(E::load16(simd, samples, j * stride));
    }
    if still(simd, &halves[0]) && still(simd, &halves[1]) {
        return;
    }
    for j in REACH - read..REACH - 2 {
        (halves[0][j], halves[1][j]) = simd.split_i16x16(E::load16(simd, samples, j * stride));
    }
    for j in REACH + 2..REACH + read {
        (halves[0][j], halves[1][j]) = simd.split_i16x16(E::load16(simd, samples, j * stride));
    }
    let sides = {
        #[inline(always)]
        |j: usize| portable::sides(simd, halves[0][j], halves[1][j])
    };
    let Some((width, ramp)) = decide(simd, sides, edges, WIDEST) else {
        return;
    };
    let ramp = HALF_SEGMENTS.map(|segments| ramp.spread(simd, &segments));
    if filter::<S, WIDEST, 2>(simd, &mut halves, ramp, width, max_sample, step) {
        let [low, high] = halves;
        for j in 0..WIDEST {
            if j == width {
                break;
            }
            for j in [REACH + j, REACH - 1 - j] {
                E::store16(
                    simd,
                    samples,
                    j * stride,
                    simd.combine_i16x8(low[j], high[j]),
                );
            }
        }
    }
}

mod portable {
    use fearless_simd::{Bytes, Simd, SimdBase, i16x8, i32x4, i64x2, u8x16, u16x8, u32x4, u64x2};

    use super::{
        CLAMP, DeblockEdge, EdgeSample, LINES, Q_FIRST, REACH, ROWS, SEGMENTS, W_MULT, WIDTHS,
    };

    pub(super) const DECISION_LINES: [usize; 8] = [0, 4, 8, 12, 3, 7, 11, 15];
    pub(super) const OTHER_LINES: [usize; 8] = [1, 2, 5, 6, 9, 10, 13, 14];

    pub(super) const OTHER_SEGMENTS: [u8; 16] = segments(OTHER_LINES);
    pub(super) const HALF_SEGMENTS: [[u8; 16]; 2] = [
        segments([0, 1, 2, 3, 4, 5, 6, 7]),
        segments([8, 9, 10, 11, 12, 13, 14, 15]),
    ];

    const fn segments(lines: [usize; 8]) -> [u8; 16] {
        let mut segments = [0; 8];
        let mut lane = 0;
        while lane < 8 {
            segments[lane] = lines[lane] / LINES;
            lane += 1;
        }
        words(segments)
    }

    const fn words(words: [usize; 8]) -> [u8; 16] {
        let mut bytes = [0; 16];
        let mut byte = 0;
        while byte < 16 {
            bytes[byte] = (words[byte / 2] * 2 + byte % 2) as u8;
            byte += 1;
        }
        bytes
    }

    const SIDES: [u8; 16] = words(DECISION_LINES);

    const fn field(low: u8, high: u8) -> [u8; 16] {
        let mut bytes = [0; 16];
        let mut byte = 0;
        while byte < 16 {
            let edge = (byte / 2 % SEGMENTS * 8) as u8;
            bytes[byte] = edge + if byte % 2 == 0 { low } else { high };
            byte += 1;
        }
        bytes
    }

    const START: [i16; 8] = ramp_table(true);
    const STEP: [i16; 8] = ramp_table(false);

    const fn ramp_table(start: bool) -> [i16; 8] {
        let mut table = [0; 8];
        let mut index = 1;
        while index < WIDTHS.len() {
            let width = WIDTHS[index];
            let scale = if start { width as i32 } else { 1 };
            let mul = if cfg!(target_arch = "aarch64") {
                16
            } else {
                64
            };
            table[index] = (W_MULT[width - 1] * scale * mul) as i16;
            index += 1;
        }
        table
    }

    pub(super) trait Step<S: Simd>: Fn(S, i16x8<S>, i16x8<S>) -> i16x8<S> + Copy {}

    impl<S: Simd, F: Fn(S, i16x8<S>, i16x8<S>) -> i16x8<S> + Copy> Step<S> for F {}

    #[cfg(any(test, not(target_arch = "aarch64")))]
    #[inline(always)]
    pub(super) fn ramp_step<S: Simd>(simd: S, delta: i16x8<S>, weight: i16x8<S>) -> i16x8<S> {
        let weight = if cfg!(target_arch = "aarch64") {
            weight << 2
        } else {
            weight
        };
        let (low, high) = simd.widening_mul_i16x8(delta, weight);
        (simd.unzip_high_i16x8(low.bitcast(), high.bitcast()) + 1) >> 1
    }

    pub(super) struct Ramp<S: Simd>(pub(super) [i16x8<S>; 5]);

    impl<S: Simd> Ramp<S> {
        #[inline(always)]
        pub(super) fn spread(&self, simd: S, pattern: &[u8; 16]) -> [i16x8<S>; 5] {
            let pattern = u8x16::from_slice(simd, pattern);
            splot_core::simd::lanes_from_fn(
                #[inline(always)]
                |k| {
                    simd.swizzle_dyn_within_blocks_u8x16(self.0[k].bitcast(), pattern)
                        .bitcast()
                },
            )
        }
    }

    #[inline(always)]
    pub(super) fn transpose8<S: Simd>(simd: S, x: [i16x8<S>; 8]) -> [i16x8<S>; 8] {
        let a = [
            simd.zip_low_i16x8(x[0], x[1]).bitcast::<i32x4<S>>(),
            simd.zip_high_i16x8(x[0], x[1]).bitcast::<i32x4<S>>(),
            simd.zip_low_i16x8(x[2], x[3]).bitcast::<i32x4<S>>(),
            simd.zip_high_i16x8(x[2], x[3]).bitcast::<i32x4<S>>(),
            simd.zip_low_i16x8(x[4], x[5]).bitcast::<i32x4<S>>(),
            simd.zip_high_i16x8(x[4], x[5]).bitcast::<i32x4<S>>(),
            simd.zip_low_i16x8(x[6], x[7]).bitcast::<i32x4<S>>(),
            simd.zip_high_i16x8(x[6], x[7]).bitcast::<i32x4<S>>(),
        ];
        let b = [
            simd.zip_low_i32x4(a[0], a[2]).bitcast::<i64x2<S>>(),
            simd.zip_high_i32x4(a[0], a[2]).bitcast::<i64x2<S>>(),
            simd.zip_low_i32x4(a[1], a[3]).bitcast::<i64x2<S>>(),
            simd.zip_high_i32x4(a[1], a[3]).bitcast::<i64x2<S>>(),
            simd.zip_low_i32x4(a[4], a[6]).bitcast::<i64x2<S>>(),
            simd.zip_high_i32x4(a[4], a[6]).bitcast::<i64x2<S>>(),
            simd.zip_low_i32x4(a[5], a[7]).bitcast::<i64x2<S>>(),
            simd.zip_high_i32x4(a[5], a[7]).bitcast::<i64x2<S>>(),
        ];
        [
            simd.zip_low_i64x2(b[0], b[4]).bitcast(),
            simd.zip_high_i64x2(b[0], b[4]).bitcast(),
            simd.zip_low_i64x2(b[1], b[5]).bitcast(),
            simd.zip_high_i64x2(b[1], b[5]).bitcast(),
            simd.zip_low_i64x2(b[2], b[6]).bitcast(),
            simd.zip_high_i64x2(b[2], b[6]).bitcast(),
            simd.zip_low_i64x2(b[3], b[7]).bitcast(),
            simd.zip_high_i64x2(b[3], b[7]).bitcast(),
        ]
    }

    #[inline(always)]
    pub(super) fn transpose_bytes<S: Simd>(simd: S, [a, b, c, d]: [u8x16<S>; 4]) -> [u8x16<S>; 4] {
        let quads = |x: u8x16<S>, y: u8x16<S>| {
            let (low, high) = (simd.zip_low_u8x16(x, y), simd.zip_high_u8x16(x, y));
            let (low, high) = (low.bitcast::<u16x8<S>>(), high.bitcast::<u16x8<S>>());
            (
                simd.zip_low_u16x8(low, high).bitcast::<u32x4<S>>(),
                simd.zip_high_u16x8(low, high).bitcast::<u32x4<S>>(),
            )
        };
        let ((ab_low, ab_high), (cd_low, cd_high)) = (quads(a, b), quads(c, d));
        [
            simd.zip_low_u32x4(ab_low, cd_low).bitcast(),
            simd.zip_high_u32x4(ab_low, cd_low).bitcast(),
            simd.zip_low_u32x4(ab_high, cd_high).bitcast(),
            simd.zip_high_u32x4(ab_high, cd_high).bitcast(),
        ]
    }

    #[inline(always)]
    pub(super) fn load_lines<S: Simd, E: EdgeSample>(
        simd: S,
        samples: &[E],
        stride: usize,
        lines: &[usize; 8],
        rows: &mut [i16x8<S>; ROWS],
        wide: bool,
    ) {
        let mut block = {
            #[inline(always)]
            |at: usize| {
                let columns = E::load_columns(simd, samples, stride, lines, at);
                for (row, values) in rows[at..].iter_mut().zip(columns) {
                    *row = values;
                }
            }
        };
        if wide {
            block(0);
            block(REACH);
        } else {
            block(REACH / 2);
        }
    }

    #[inline(always)]
    pub(super) fn store_lines<S: Simd, E: EdgeSample>(
        simd: S,
        samples: &mut [E],
        stride: usize,
        lines: &[usize; 8],
        rows: &[i16x8<S>; ROWS],
        wide: bool,
    ) {
        let mut block = {
            #[inline(always)]
            |at: usize| {
                let columns = core::array::from_fn(|k| rows[at + k]);
                E::store_columns(simd, samples, stride, lines, at, columns);
            }
        };
        if wide {
            block(0);
            block(REACH);
        } else {
            block(REACH / 2);
        }
    }

    #[inline(always)]
    pub(super) fn sides<S: Simd>(simd: S, low: i16x8<S>, high: i16x8<S>) -> i16x8<S> {
        let pattern = u8x16::from_slice(simd, &SIDES);
        simd.concat_swizzle_dyn_u8x16(low.bitcast(), high.bitcast(), pattern)
            .bitcast()
    }

    #[inline(always)]
    pub(super) fn still<S: Simd>(simd: S, rows: &[i16x8<S>; ROWS]) -> bool {
        let s = |j: usize| rows[REACH - 2 + j];
        let inner = (s(0) - s(3) + (s(2) - s(1)) * 3).abs();
        !simd.any_true_mask16x8(inner.simd_gt(i16x8::splat(simd, 2)))
    }

    #[inline(always)]
    fn lookup<S: Simd>(simd: S, table: &[i16; 8], index: i16x8<S>) -> i16x8<S> {
        let bytes = (index * 0x0202 + 0x0100).bitcast::<u8x16<S>>();
        let table = i16x8::from_slice(simd, table).bitcast::<u8x16<S>>();
        simd.swizzle_dyn_within_blocks_u8x16(table, bytes).bitcast()
    }

    #[inline(always)]
    fn widths<S: Simd, V: fearless_simd::SimdInt<S, Element = i16>>(
        simd: S,
        [q, side, max_pos, max_neg, flags]: [V; 5],
        widest: usize,
        sides: impl Fn(usize) -> V,
        mean: impl Fn(V) -> V,
    ) -> [V; 3] {
        use fearless_simd::Select as _;
        let e = {
            #[inline(always)]
            |j: isize| sides((REACH as isize + j) as usize)
        };
        let splat = {
            #[inline(always)]
            |value: i16| V::splat(simd, value)
        };
        let zero = splat(0);
        let count = {
            #[inline(always)]
            |mask: V::Mask| mask.select(splat(1), zero)
        };
        let second = {
            #[inline(always)]
            |a: V, b: V, c: V| mean((a + c - b - b).abs())
        };
        let (em2, em1, e0, e1) = (e(-2), e(-1), e(0), e(1));
        let high_deriv = second(e(-3), em2, em1).max(second(e0, e1, e(2)));
        let one = q.min(side).simd_gt(zero) & high_deriv.simd_le(side);
        let mut index = count(one);
        if widest > 1 {
            let transition = second(em2, em1, e0) + second(em1, e0, e1);
            let passes = {
                #[inline(always)]
                |side_limit: V, q_limit: V| {
                    high_deriv.simd_le(side_limit) & transition.simd_le(q_limit)
                }
            };
            let two = one & max_pos.simd_gt(splat(1)) & passes(side >> 2, q << 2);
            let three = two & passes(side >> 3, q * 3);
            let toward = {
                #[inline(always)]
                |edge: V, inner: V, outer: V, n: i16| {
                    mean((edge - outer - (edge - inner) * n).abs())
                }
            };
            let ends = {
                #[inline(always)]
                |dist: i16, end: V| {
                    let reach = dist as isize;
                    let neg = max_neg.simd_lt(splat(dist))
                        | toward(em1, em2, e(-reach - 1), dist).simd_le(end);
                    neg & toward(e0, e1, e(reach), dist).simd_le(end)
                }
            };
            let three = three & ends(3, (side * 3) >> 4);
            index += count(two) + count(three);
            if widest > 3 {
                let wide = {
                    #[inline(always)]
                    |previous, dist: i16, q_first: i32, end| {
                        let q_limit = (q * q_first as i16) >> 4;
                        previous
                            & max_pos.simd_ge(splat(dist))
                            & transition.simd_le(q_limit)
                            & ends(dist.min(7), end)
                    }
                };
                let four = wide(three, 4, Q_FIRST[0], side >> 2);
                index += count(four);
                if widest > 4 {
                    let six = wide(four, 6, Q_FIRST[2], (side * 6) >> 4);
                    index += count(six);
                    if widest > 6 {
                        index += count(wide(six, 8, Q_FIRST[4], side >> 1));
                    }
                }
            }
        }
        let neg_cap = max_neg - count(max_neg.simd_gt(splat(4))) - count(max_neg.simd_gt(splat(6)));
        let keep = {
            #[inline(always)]
            |index: V, bit: i16| (flags & bit).simd_eq(zero).select(index, zero)
        };
        [index, keep(index, 2), keep(index.min(neg_cap), 1)]
    }

    #[cfg(target_arch = "x86_64")]
    #[inline(always)]
    pub(super) fn filter_words<S, V, R>(
        simd: S,
        rows: &mut [R; ROWS],
        fields: [V; 5],
        writes: usize,
        mean: impl Fn(V) -> V,
        lookup: impl Fn([i16; 8], V) -> V,
        mulhrs: impl Fn(V, V) -> V,
    ) -> bool
    where
        S: Simd,
        V: fearless_simd::SimdInt<S, Element = i16> + fearless_simd::SimdFrom<R, S> + Into<R>,
        R: Copy,
    {
        use fearless_simd::SimdMask as _;
        let row = {
            #[inline(always)]
            |i: usize| V::simd_from(simd, rows[i])
        };
        let zero = V::splat(simd, 0);
        let threshold = if writes == 1 { 3 } else { 2 };
        let inner = row(REACH - 2) - row(REACH + 1) + (row(REACH) - row(REACH - 1)) * 3;
        if !inner.abs().simd_gt(V::splat(simd, threshold)).any_true() {
            return false;
        }
        let [index, pos, neg] = widths(simd, fields, writes, row, mean);
        if !index.simd_gt(zero).any_true() {
            return false;
        }
        let cap = fields[0] * lookup(CLAMP, index);
        let delta = (inner << 2).max(zero - cap).min(cap);
        for (j, weights) in super::RAMP.iter().take(writes).enumerate() {
            let quarter = weights.map(|weight| weight / 4);
            let ramp = {
                #[inline(always)]
                |i| mulhrs(delta, lookup(quarter, i))
            };
            let (p, n) = (REACH + j, REACH - 1 - j);
            rows[p] = (V::simd_from(simd, rows[p]) - ramp(pos)).into();
            rows[n] = (V::simd_from(simd, rows[n]) + ramp(neg)).into();
        }
        true
    }

    #[inline(always)]
    pub(super) fn decide<S: Simd>(
        simd: S,
        sides: impl Fn(usize) -> i16x8<S>,
        edges: &[DeblockEdge; SEGMENTS],
        widest: usize,
    ) -> Option<(usize, Ramp<S>)> {
        splot_core::in_scope!(simd, {
            let packed = edges.map(|edge| edge.0);
            let (low, high) = (
                u64x2::from_slice(simd, &packed[..2]).bitcast::<u8x16<S>>(),
                u64x2::from_slice(simd, &packed[2..]).bitcast::<u8x16<S>>(),
            );
            let pick = {
                #[inline(always)]
                |pattern: &[u8; 16]| -> i16x8<S> {
                    let pattern = u8x16::from_slice(simd, pattern);
                    simd.concat_swizzle_dyn_u8x16(low, high, pattern).bitcast()
                }
            };
            let (q, side) = (pick(&field(0, 1)), pick(&field(2, 3)));
            let (max_pos, max_neg) = (pick(&field(4, 7)), pick(&field(5, 7)));
            let flags = pick(&field(6, 7));
            let mean = {
                #[inline(always)]
                |x: i16x8<S>| {
                    let x = x.bitcast::<u16x8<S>>();
                    let slid = simd.slide_u16x8::<4>(x, x);
                    #[cfg(target_arch = "aarch64")]
                    if let Some(token) = simd.level().as_neon() {
                        let out = super::neon::rhadd_u16(
                            token,
                            u16x8::from_slice(token, &x.to_array()),
                            u16x8::from_slice(token, &slid.to_array()),
                        )
                        .to_array();
                        return u16x8::from_slice(simd, &out).bitcast::<i16x8<S>>();
                    }
                    ((x + slid + 1) >> 1).bitcast::<i16x8<S>>()
                }
            };
            let [index, pos, neg] = widths(
                simd,
                [q, side, max_pos, max_neg, flags],
                widest,
                sides,
                mean,
            );
            let widest = simd.reduce_max_i16x8(index);
            if widest <= 0 {
                return None;
            }
            let ramp = Ramp([
                q * lookup(simd, &CLAMP, index),
                lookup(simd, &START, pos),
                lookup(simd, &STEP, pos),
                lookup(simd, &START, neg),
                lookup(simd, &STEP, neg),
            ]);
            Some((WIDTHS[widest as usize], ramp))
        })
    }

    #[inline(always)]
    pub(super) fn filter<S: Simd, const WIDEST: usize, const N: usize>(
        simd: S,
        halves: &mut [[i16x8<S>; ROWS]; N],
        mut ramps: [[i16x8<S>; 5]; N],
        width: usize,
        max_sample: i16,
        step: impl Step<S>,
    ) -> bool {
        let zero = i16x8::splat(simd, 0);
        let high_sample = i16x8::splat(simd, max_sample);
        let deltas: [i16x8<S>; N] = splot_core::simd::lanes_from_fn(
            #[inline(always)]
            |h| {
                let s = {
                    #[inline(always)]
                    |j: isize| halves[h][(REACH as isize + j) as usize]
                };
                let clamp = ramps[h][0];
                ((s(-2) - s(1) + (s(0) - s(-1)) * 3) << 2)
                    .max(zero - clamp)
                    .min(clamp)
            },
        );
        for j in 0..WIDEST {
            if j == width {
                break;
            }
            let diffs: [[i16x8<S>; 2]; N] = splot_core::simd::lanes_from_fn(
                #[inline(always)]
                |h| {
                    [
                        step(simd, deltas[h], ramps[h][1]),
                        step(simd, deltas[h], ramps[h][3]),
                    ]
                },
            );
            if j == 0 {
                let mut moved = zero;
                for [curr, prev] in diffs {
                    moved = moved | curr | prev;
                }
                if !simd.any_true_mask16x8(moved.simd_ne(zero)) {
                    return false;
                }
            }
            for (h, [curr, prev]) in diffs.into_iter().enumerate() {
                let rows = &mut halves[h];
                rows[REACH + j] = (rows[REACH + j] - curr).max(zero).min(high_sample);
                rows[REACH - 1 - j] = (rows[REACH - 1 - j] + prev).max(zero).min(high_sample);
                let ramp = &mut ramps[h];
                for k in [1, 3] {
                    ramp[k] = simd
                        .saturating_sub_u16x8(ramp[k].bitcast(), ramp[k + 1].bitcast())
                        .bitcast();
                }
            }
        }
        true
    }
}

#[cfg(not(target_arch = "aarch64"))]
use portable::ramp_step;

#[cfg(target_arch = "aarch64")]
use neon::ramp_step;

#[cfg(target_arch = "aarch64")]
mod neon {
    use fearless_simd::{Neon, SimdInto, i16x8, u16x8};

    fearless_simd::kernel!(
        #[inline(always)]
        pub(super) fn ramp_step(
            token: Neon,
            delta: i16x8<Neon>,
            weight: i16x8<Neon>,
        ) -> i16x8<Neon> {
            use core::arch::aarch64::vqrdmulhq_s16;
            vqrdmulhq_s16(delta.into(), weight.into()).simd_into(token)
        }
    );

    fearless_simd::kernel!(
        #[inline(always)]
        pub(super) fn rhadd_u16(token: Neon, a: u16x8<Neon>, b: u16x8<Neon>) -> u16x8<Neon> {
            use core::arch::aarch64::vrhaddq_u16;
            vrhaddq_u16(a.into(), b.into()).simd_into(token)
        }
    );
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn transpose_lanes<V: Copy>(
    rows: [V; 8],
    pairs: impl Fn(V, V) -> [V; 2],
    quads: impl Fn(V, V) -> [V; 2],
    octets: impl Fn(V, V) -> [V; 2],
) -> [V; 8] {
    let pairs = [0, 2, 4, 6].map(
        #[inline(always)]
        |i| pairs(rows[i], rows[i + 1]),
    );
    let quads = [0, 2].map(
        #[inline(always)]
        |i| {
            [0, 1].map(
                #[inline(always)]
                |j| quads(pairs[i][j], pairs[i + 1][j]),
            )
        },
    );
    let [a, b, c, d] = [0, 1, 2, 3].map(
        #[inline(always)]
        |k| octets(quads[0][k / 2][k % 2], quads[1][k / 2][k % 2]),
    );
    [a[0], a[1], b[0], b[1], c[0], c[1], d[0], d[1]]
}

#[cfg(target_arch = "x86_64")]
mod avx2 {
    use core::arch::x86_64::*;

    use fearless_simd::{SimdBase, SimdFrom, i16x16, i64x4, kernel, u16x8, u16x16};

    use super::avx2_u8::MAX_STRIDE;
    use super::{REACH, ROWS};

    kernel!(
        #[inline(always)]
        fn segment_mean(token: Avx2, x: __m256i) -> __m256i {
            let first = _mm256_setr_epi8(
                0, 1, 0, 1, 0, 1, 0, 1, 8, 9, 8, 9, 8, 9, 8, 9, 0, 1, 0, 1, 0, 1, 0, 1, 8, 9, 8, 9,
                8, 9, 8, 9,
            );
            let last = _mm256_setr_epi8(
                6, 7, 6, 7, 6, 7, 6, 7, 14, 15, 14, 15, 14, 15, 14, 15, 6, 7, 6, 7, 6, 7, 6, 7, 14,
                15, 14, 15, 14, 15, 14, 15,
            );
            _mm256_avg_epu16(_mm256_shuffle_epi8(x, first), _mm256_shuffle_epi8(x, last))
        }
    );

    kernel!(
        #[inline(always)]
        fn field(token: Avx2, packed: __m256i, low: i8, high: i8) -> __m256i {
            let (low2, high2) = (low + 8, if high < 0 { high } else { high + 8 });
            let pattern = _mm256_setr_epi8(
                low, high, low, high, low, high, low, high, low2, high2, low2, high2, low2, high2,
                low2, high2, low, high, low, high, low, high, low, high, low2, high2, low2, high2,
                low2, high2, low2, high2,
            );
            _mm256_shuffle_epi8(packed, pattern)
        }
    );

    kernel!(
        #[inline(always)]
        fn table(token: Avx2, values: [i16; 8], bytes: __m256i) -> __m256i {
            let table = _mm256_setr_epi16(
                values[0], values[1], values[2], values[3], values[4], values[5], values[6],
                values[7], values[0], values[1], values[2], values[3], values[4], values[5],
                values[6], values[7],
            );
            _mm256_shuffle_epi8(table, bytes)
        }
    );

    kernel!(
        #[inline(always)]
        fn table_bytes(token: Avx2, index: __m256i) -> __m256i {
            _mm256_add_epi16(
                _mm256_mullo_epi16(index, _mm256_set1_epi16(0x0202)),
                _mm256_set1_epi16(0x0100),
            )
        }
    );

    kernel!(
        #[inline(always)]
        fn load_u16(token: Avx2, samples: &[u16], at: usize) -> __m256i {
            u16x16::from_slice(token, &samples[at..at + 16]).into()
        }
    );

    kernel!(
        #[inline(always)]
        fn store_u16(token: Avx2, samples: &mut [u16], at: usize, x: __m256i, max: __m256i) {
            let clipped = _mm256_min_epi16(_mm256_max_epi16(x, _mm256_setzero_si256()), max);
            u16x16::simd_from(token, clipped).store_slice(&mut samples[at..at + 16]);
        }
    );

    kernel!(
        #[inline(always)]
        fn load_halves(token: Avx2, samples: &[u16], low: usize, high: usize) -> __m256i {
            let half =
                |at: usize| -> __m128i { u16x8::from_slice(token, &samples[at..at + 8]).into() };
            _mm256_set_m128i(half(high), half(low))
        }
    );

    kernel!(
        #[inline(always)]
        fn store_halves(
            token: Avx2,
            samples: &mut [u16],
            lines: (usize, usize),
            x: __m256i,
            max: __m256i,
        ) {
            let (low, high) = lines;
            let clipped = _mm256_min_epi16(_mm256_max_epi16(x, _mm256_setzero_si256()), max);
            u16x8::simd_from(token, _mm256_castsi256_si128(clipped))
                .store_slice(&mut samples[low..low + 8]);
            u16x8::simd_from(token, _mm256_extracti128_si256::<1>(clipped))
                .store_slice(&mut samples[high..high + 8]);
        }
    );

    kernel!(
        #[inline(always)]
        fn transpose_halves(token: Avx2, x: [__m256i; 8]) -> [__m256i; 8] {
            super::transpose_lanes(
                x,
                #[inline(always)]
                |a, b| [_mm256_unpacklo_epi16(a, b), _mm256_unpackhi_epi16(a, b)],
                #[inline(always)]
                |a, b| [_mm256_unpacklo_epi32(a, b), _mm256_unpackhi_epi32(a, b)],
                #[inline(always)]
                |a, b| [_mm256_unpacklo_epi64(a, b), _mm256_unpackhi_epi64(a, b)],
            )
        }
    );

    macro_rules! chunk_kernel {
        ($name:ident, $reach:expr) => {
            kernel!(
                #[inline]
                fn $name<const VERTICAL: bool>(
                    token: Avx2,
                    samples: &mut [u16],
                    stride: usize,
                    first: usize,
                    packed: [i64; 4],
                    max_sample: i16,
                ) {
                    let max = _mm256_set1_epi16(max_sample);
                    let mut rows = [_mm256_setzero_si256(); ROWS];
                    let origin = if VERTICAL {
                        first - REACH
                    } else {
                        first - REACH * stride
                    };
                    let Some(samples) =
                        samples.get_mut(origin..origin + (ROWS - 1) * stride + ROWS)
                    else {
                        return;
                    };
                    if stride > MAX_STRIDE {
                        return;
                    }
                    let blocks: &[usize] = if $reach == 3 {
                        &[REACH / 2]
                    } else {
                        &[0, REACH]
                    };
                    let halves =
                        |line: usize, at: usize| (line * stride + at, (line + 8) * stride + at);
                    if VERTICAL {
                        for &at in blocks {
                            let lines = core::array::from_fn(|line| {
                                let (low, high) = halves(line, at);
                                load_halves(token, samples, low, high)
                            });
                            for (row, column) in
                                rows[at..].iter_mut().zip(transpose_halves(token, lines))
                            {
                                *row = column;
                            }
                        }
                    } else {
                        for j in REACH - $reach..REACH + $reach {
                            rows[j] = load_u16(token, samples, j * stride);
                        }
                    }
                    let packed = i64x4::load_array(token, packed).into();
                    let word = {
                        #[inline(always)]
                        |v: __m256i| i16x16::simd_from(token, v)
                    };
                    let load = {
                        #[inline(always)]
                        |lo, hi| word(field(token, packed, lo, hi))
                    };
                    if !super::portable::filter_words(
                        token,
                        &mut rows,
                        [
                            load(0, 1),
                            load(2, 3),
                            load(4, -128),
                            load(5, -128),
                            load(6, -128),
                        ],
                        super::chunk_writes($reach),
                        #[inline(always)]
                        |v| word(segment_mean(token, v.into())),
                        #[inline(always)]
                        |values, indices| {
                            word(table(token, values, table_bytes(token, indices.into())))
                        },
                        #[inline(always)]
                        |a, b| word(_mm256_mulhrs_epi16(a.into(), b.into())),
                    ) {
                        return;
                    }
                    if VERTICAL {
                        let stores: &[usize] = if $reach == REACH {
                            &[0, REACH]
                        } else {
                            &[REACH / 2]
                        };
                        for &at in stores {
                            let columns = core::array::from_fn(|k| rows[at + k]);
                            for (line, values) in
                                transpose_halves(token, columns).into_iter().enumerate()
                            {
                                store_halves(token, samples, halves(line, at), values, max);
                            }
                        }
                        return;
                    }
                    let writes = super::chunk_writes($reach);
                    for j in REACH - writes..REACH + writes {
                        store_u16(token, samples, j * stride, rows[j], max);
                    }
                }
            );
        };
    }

    #[inline]
    pub(super) fn chunk_u16<const VERTICAL: bool>(
        token: fearless_simd::Avx2,
        samples: &mut [u16],
        stride: usize,
        first: usize,
        packed: [i64; 4],
        reach: usize,
        max_sample: i16,
    ) {
        chunk_kernel!(narrow, 3);
        chunk_kernel!(middle, 5);
        chunk_kernel!(wide, REACH);
        match reach {
            3 => narrow::<VERTICAL>(token, samples, stride, first, packed, max_sample),
            5 => middle::<VERTICAL>(token, samples, stride, first, packed, max_sample),
            _ => wide::<VERTICAL>(token, samples, stride, first, packed, max_sample),
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[path = "edges_wide.rs"]
mod avx512;

#[cfg(target_arch = "x86_64")]
#[path = "edges_u8.rs"]
mod avx2_u8;

#[cfg(test)]
#[path = "edges_tests.rs"]
mod tests;
