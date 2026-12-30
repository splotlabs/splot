// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The AVX2 4x4 and 8x8 register cells of `super`: both passes of a cell in registers, the vertical pass reading its rows from the horizontal groups.

use super::{Horizontal, SKIPPED, load16, store_rows};
use crate::PlaneSlice;
use crate::subpel_mc::block::{Block, Geometry, PASSES, Passes, Taps, Window, is_cell, reach};
use crate::subpel_mc::cell::{Cell, Plane, Shape, Written, alone, cover};
use crate::subpel_mc::{
    BILINEAR, CellPlacement, NUM_FILTER_TYPES, NUM_PHASES, SCALE_SUBPEL_BITS, SUBPEL_MASK,
};
use core::arch::x86_64::*;
use fearless_simd::{Avx2, i16x16, i32x4, prelude::*, u8x16, u8x32, u32x8};

const NARROW_ROWS: [u8; 32] = {
    let mut out = [0x80; 32];
    let mut lane = 0;
    while lane < 32 {
        if lane % 2 == 0 {
            let word = (lane % 16) / 2;
            out[lane] = ((word / 4) * 8 + word % 4) as u8;
        }
        lane += 1;
    }
    out
};

#[derive(Clone, Copy)]
pub(in crate::subpel_mc::eight_bit) struct Reads {
    pub(in crate::subpel_mc::eight_bit) base: u32,
    pub(in crate::subpel_mc::eight_bit) stride: u32,
    pub(in crate::subpel_mc::eight_bit) rows: Option<[u32; 16]>,
    pub(in crate::subpel_mc::eight_bit) start: i8,
    pub(in crate::subpel_mc::eight_bit) high: i8,
}

impl Reads {
    pub(in crate::subpel_mc::eight_bit) fn of(block: &Block<'_, u8>, size: usize) -> Option<Self> {
        if block.w != size || !is_cell(size, block.h, block.horizontal, block.vertical) {
            return None;
        }
        let stride = read_stride([block.stride, 0, 0, block.source.len()])?;
        Some(Self::in_place(block.origin as u32, stride))
    }

    pub(in crate::subpel_mc::eight_bit) const fn in_place(base: u32, stride: u32) -> Self {
        Self {
            base,
            stride,
            rows: None,
            start: 0,
            high: 15,
        }
    }
}

/// The stride of a plane whose samples [`Reads`] can address.
pub(in crate::subpel_mc::eight_bit) fn read_stride([stride, .., len]: Geometry) -> Option<u32> {
    u32::try_from(len).ok()?;
    u32::try_from(stride).ok().filter(|&stride| stride >= 16)
}

fearless_simd::kernel!(
    #[inline(never)]
    fn clamped(
        t: Avx2,
        at: [i32; 2],
        geometry: &Geometry,
        bounds: [i32; 4],
        stride32: u32,
    ) -> Option<Reads> {
        let [stride, width, rows, len] = *geometry;
        let bound = |value: i32, size: usize| value.max(0).min(size as i32 - 1);
        let (first_x, last_x) = (bound(bounds[0], width), bound(bounds[2], width));
        let (first, last) = (bound(bounds[1], rows), bound(bounds[3], rows));
        if first_x > last_x || first > last {
            return None;
        }
        let column = at[0].max(first_x).min(last_x);
        if last as usize * stride + column as usize + 16 > len {
            return None;
        }
        let start = at[0].max(first_x - 16).min(last_x + 16) - column;
        let reads = Reads {
            base: column as u32,
            stride: stride32,
            rows: Some(row_offsets(t, at[1], [first, last], stride32)),
            start: start as i8,
            high: (last_x - column).min(15) as i8,
        };
        Some(reads)
    }
);

#[inline]
#[target_feature(enable = "avx2")]
fn row_offsets(t: Avx2, top: i32, [first, last]: [i32; 2], stride: u32) -> [u32; 16] {
    let top = _mm256_set1_epi32(top.max(first - 16).min(last));
    let (first, last) = (_mm256_set1_epi32(first), _mm256_set1_epi32(last));
    let mut out = [0; 16];
    for (half, lanes) in out.as_chunks_mut::<8>().0.iter_mut().enumerate() {
        let rows = _mm256_add_epi32(top, _mm256_setr_epi32(0, 1, 2, 3, 4, 5, 6, 7));
        let rows = _mm256_add_epi32(rows, _mm256_set1_epi32(8 * half as i32));
        let rows = _mm256_min_epi32(_mm256_max_epi32(rows, first), last);
        let offsets = _mm256_mullo_epi32(rows, _mm256_set1_epi32(stride as i32));
        u32x8::<Avx2>::simd_from(t, offsets).store_array(lanes);
    }
    out
}

#[inline(never)]
#[target_feature(enable = "avx2")]
fn groups<const W: usize, const G: usize, const PUT: bool, const N: usize>(
    t: Avx2,
    source: [&[u8]; N],
    reads: &Reads,
    horizontal: Option<&Taps>,
    vertical: Option<&Taps>,
) -> [[__m256i; G]; N] {
    let taps = (horizontal.unwrap_or(&SKIPPED), vertical.unwrap_or(&SKIPPED));
    let clamped = !PUT && reads.rows.is_some();
    let (hc, vc) = (taps.0.count, taps.1.count);
    let mut out = [[_mm256_setzero_si256(); G]; N];
    macro_rules! run_all {
        ($f:expr) => {
            for i in 0..N {
                out[i] = $f(source[i]);
            }
        };
    }
    match (W, hc, vc, clamped) {
        (8, 4, 4, false) => run_all!(|s| predict_fast::<W, G, 4, 4, PUT, false>(t, s, reads, taps)),
        (8, 3, 3, false) => run_all!(|s| predict_fast::<W, G, 3, 3, PUT, false>(t, s, reads, taps)),
        (8, 4, 4, true) => run_all!(|s| predict_fast::<W, G, 4, 4, PUT, true>(t, s, reads, taps)),
        (4, 2, 2, false) => run_all!(|s| predict_fast::<W, G, 2, 2, PUT, false>(t, s, reads, taps)),
        (4, 2, 2, true) => run_all!(|s| predict_fast::<W, G, 2, 2, PUT, true>(t, s, reads, taps)),
        (_, _, _, false) => run_all!(|s| predict_one::<W, G, PUT, false>(t, s, reads, taps)),
        (_, _, _, true) => run_all!(|s| predict_one::<W, G, PUT, true>(t, s, reads, taps)),
    }
    out
}

#[inline]
pub(in crate::subpel_mc::eight_bit) fn output_stride(stride: usize) -> Option<u32> {
    u32::try_from(stride)
        .ok()
        .filter(|&stride| stride <= u32::MAX / 8)
}

macro_rules! store_average {
    ($t:expr, $w:ident, [$first:expr, $second:expr], $forward:expr, $output:expr, $stride:expr) => {{
        let (t, forward, output, stride) = ($t, $forward, $output, $stride);
        let pairs = $first.into_iter().zip($second);
        if forward == 8 {
            let round = _mm256_set1_epi16(1 << 10);
            for (group, (a, b)) in (0..).zip(pairs) {
                let blended = _mm256_mulhrs_epi16(_mm256_add_epi16(a, b), round);
                store_rows::<$w, u32>(t, output, 2 * group * stride, stride, blended);
            }
        } else {
            let weights = _mm256_set1_epi32((forward & 0xffff) | ((16 - forward) << 16));
            let bias = _mm256_set1_epi32(1 << 7);
            for (group, (a, b)) in (0..).zip(pairs) {
                let low = _mm256_madd_epi16(_mm256_unpacklo_epi16(a, b), weights);
                let high = _mm256_madd_epi16(_mm256_unpackhi_epi16(a, b), weights);
                let blended = _mm256_packs_epi32(
                    _mm256_srai_epi32::<8>(_mm256_add_epi32(low, bias)),
                    _mm256_srai_epi32::<8>(_mm256_add_epi32(high, bias)),
                );
                store_rows::<$w, u32>(t, output, 2 * group * stride, stride, blended);
            }
        }
    }};
}

#[inline]
#[target_feature(enable = "avx2")]
fn compound_blocks<const W: usize, const G: usize>(
    t: Avx2,
    blocks: [&Block<'_, u8>; 2],
    forward: i32,
    output: &mut [u8],
    stride: u32,
) -> Option<()> {
    let [first] = groups::<W, G, false, 1>(
        t,
        [blocks[0].source],
        &Reads::of(blocks[0], W)?,
        blocks[0].horizontal,
        blocks[0].vertical,
    );
    let [second] = groups::<W, G, false, 1>(
        t,
        [blocks[1].source],
        &Reads::of(blocks[1], W)?,
        blocks[1].horizontal,
        blocks[1].vertical,
    );
    store_average!(t, W, [first, second], forward, output, stride);
    Some(())
}

fearless_simd::kernel!(
    #[inline]
    pub(in crate::subpel_mc) fn compound(
        t: Avx2,
        blocks: [&Block<'_, u8>; 2],
        size: usize,
        forward: i32,
        output: &mut [u8],
        stride: usize,
    ) -> bool {
        let Some(stride) = output_stride(stride) else {
            return false;
        };
        if size == 4 {
            compound_blocks::<4, 1>(t, blocks, forward, output, stride)
        } else {
            compound_blocks::<8, 4>(t, blocks, forward, output, stride)
        }
        .is_some()
    }
);

fearless_simd::kernel!(
    #[inline]
    pub(in crate::subpel_mc) fn put(
        t: Avx2,
        block: &Block<'_, u8>,
        size: usize,
        output: &mut [u8],
        stride: usize,
    ) -> bool {
        let Some(reads) = Reads::of(block, size) else {
            return false;
        };
        let (source, h, v) = (block.source, block.horizontal, block.vertical);
        if size == 4 {
            let [[values]] = groups::<4, 1, true, 1>(t, [source], &reads, h, v);
            store_rows::<4, usize>(t, output, 0, stride, values);
            return true;
        }
        let [groups] = groups::<8, 4, true, 1>(t, [source], &reads, h, v);
        for (group, values) in groups.into_iter().enumerate() {
            store_rows::<8, usize>(t, output, 2 * group * stride, stride, values);
        }
        true
    }
);

#[inline]
#[target_feature(enable = "avx2")]
fn window_groups<const W: usize, const G: usize>(
    t: Avx2,
    view: &PlaneSlice<'_, u8>,
    window: &Window,
    bounds: [i32; 4],
) -> Option<[__m256i; G]> {
    if usize::from(window.w) != W || !is_cell(W, W, window.horizontal, window.vertical) {
        return None;
    }
    let (geometry, at) = (view.geometry(), [window.column, window.row]);
    let stride = read_stride(geometry)?;
    let reads = match window.origin(geometry, bounds) {
        Some(base) => Reads::in_place(base as u32, stride),
        None => clamped(t, at, &geometry, bounds, stride)?,
    };
    let [group] = groups::<W, G, false, 1>(
        t,
        [view.samples()],
        &reads,
        window.horizontal,
        window.vertical,
    );
    Some(group)
}

fearless_simd::kernel!(
    #[inline]
    pub(in crate::subpel_mc) fn compound_windows(
        t: Avx2,
        views: [&PlaneSlice<'_, u8>; 2],
        windows: &[Window; 2],
        bounds: [[i32; 4]; 2],
        forward: i32,
        output: &mut [u8],
        stride: usize,
    ) -> bool {
        let size = usize::from(windows[0].w);
        let fits = (size - 1) * stride + size <= output.len() && stride >= size;
        let Some(stride) =
            output_stride(stride).filter(|_| fits && usize::from(windows[1].w) == size)
        else {
            return false;
        };
        if size == 4 {
            windows_cell::<4, 1>(t, views, windows, bounds, forward, output, stride)
        } else {
            windows_cell::<8, 4>(t, views, windows, bounds, forward, output, stride)
        }
        .is_some()
    }
);

#[inline]
#[target_feature(enable = "avx2")]
fn windows_cell<const W: usize, const G: usize>(
    t: Avx2,
    views: [&PlaneSlice<'_, u8>; 2],
    windows: &[Window; 2],
    bounds: [[i32; 4]; 2],
    forward: i32,
    output: &mut [u8],
    stride: u32,
) -> Option<()> {
    let first = window_groups::<W, G>(t, views[0], &windows[0], bounds[0])?;
    let second = window_groups::<W, G>(t, views[1], &windows[1], bounds[1])?;
    store_average!(t, W, [first, second], forward, output, stride);
    Some(())
}

fearless_simd::kernel!(
    #[inline]
    pub(in crate::subpel_mc) fn program(
        t: Avx2,
        planes: &mut [Option<Plane<'_, '_, u8>>; 2],
        shape: &Shape,
        cells: &[Cell],
        clip: (i32, u16),
    ) -> Written {
        let &(filter, size, frame) = shape;
        let key = (filter, frame);
        if let (4, [Some(u), Some(v)]) = (size, &mut *planes) {
            return run_program::<4, 1, 2>(t, [u, v], key, cells, clip.0);
        }
        planes.each_mut().map(|plane| match (size, plane) {
            (4, Some(p)) => run_program::<4, 1, 1>(t, [p], key, cells, clip.0)[0],
            (8, Some(p)) => run_program::<8, 4, 1>(t, [p], key, cells, clip.0)[0],
            _ => [0; 4],
        })
    }
);

/// One reference of a program cell: its passes, the first column and row they read, and the index of that sample if the plane, the implicit-mask frame and the bounds hold the whole window.
type CellWindow = ([Option<&'static Taps>; 2], [i32; 2], Option<usize>);

#[expect(clippy::inline_always, reason = "per program cell")]
#[inline(always)]
fn cell_windows<const W: usize>(
    t: Avx2,
    passes: &'static Passes,
    geometry: &[Geometry; 2],
    [near, far]: [[i32; 2]; 2],
    &[(first, a), (second, b)]: &[CellPlacement; 2],
) -> [CellWindow; 2] {
    let lanes = |x: [i32; 2], y: [i32; 2]| i32x4::load_array(t, [x[0], x[1], y[0], y[1]]);
    let starts = lanes(first, second);
    let phases = (starts >> 6) & SUBPEL_MASK;
    let read = |table: [u8; NUM_PHASES]| -> i32x4<Avx2> {
        let phases = phases.bitcast::<u8x16<Avx2>>();
        u8x16::load_array(t, table).swizzle_dyn(phases).bitcast()
    };
    let at = starts >> SCALE_SUBPEL_BITS;
    let low = at - read(passes.reach[0]);
    let high = at + read(passes.reach[1]) + (W as i32 - 1);
    let from = lanes([a[0], a[1]], [b[0], b[1]]).max(0);
    let to = lanes([a[2], a[3]], [b[2], b[3]]).min(lanes(near, far));
    let outside = (from.simd_gt(low) | high.simd_gt(to)).to_bitmask();
    let (phases, low, high) = (*phases, *low, *high);
    core::array::from_fn(|r| {
        let ([stride, .., len], col, row) = (geometry[r], 2 * r, 2 * r + 1);
        let index = |line: i32| line as usize * stride + low[col] as usize;
        let inside = outside & 3 << col == 0 && index(high[row]) + reach(W) <= len;
        (
            [col, row].map(|axis| passes.taps[phases[axis] as usize % NUM_PHASES]),
            [low[col], low[row]],
            inside.then(|| index(low[row])),
        )
    })
}

#[inline(never)]
#[target_feature(enable = "avx2")]
fn run_program<const W: usize, const G: usize, const N: usize>(
    t: Avx2,
    mut planes: [&mut Plane<'_, '_, u8>; N],
    (filter, frame): (usize, Option<(usize, usize)>),
    cells: &[Cell],
    forward: i32,
) -> [[u64; 4]; N] {
    let mut written = [[0u64; 4]; N];
    let geometry = planes[0].0.map(PlaneSlice::geometry);
    let sources = [0, 1].map(|r| planes.each_ref().map(|p| p.0[r].samples()));
    let [Some(near), Some(far)] = geometry.map(read_stride) else {
        return written;
    };
    if W == 4 && filter < usize::from(BILINEAR) {
        return written;
    }
    let passes = &PASSES[filter % NUM_FILTER_TYPES];
    let (fw, fh) = frame.unwrap_or((usize::MAX, usize::MAX));
    let limits = geometry.map(|[_, w, rows, _]| [w.min(fw) as i32 - 1, rows.min(fh) as i32 - 1]);
    for (index, &([row, col], ref placements)) in cells.iter().enumerate() {
        let windows = cell_windows::<W>(t, passes, &geometry, limits, placements);
        let reads = |r: usize, stride: u32| match windows[r].2 {
            Some(base) => Some(Reads::in_place(base as u32, stride)),
            None => clamped(t, windows[r].1, &geometry[r], placements[r].1, stride),
        };
        let (Some(first), Some(second)) = (reads(0, near), reads(1, far)) else {
            continue;
        };
        let predict = |r: usize, reads: &Reads| {
            let [h, v] = windows[r].0;
            groups::<W, G, false, N>(t, sources[r], reads, h, v)
        };
        let (mut a, mut b) = (predict(0, &first), predict(1, &second));
        if windows.iter().any(|window| window.2.is_none()) {
            let alone = alone(placements, W, frame);
            for (a, b) in a.iter_mut().zip(&mut b) {
                [*a, *b] = cover::<_, i16x16<_>, _, G>(t, [*a, *b], alone);
            }
        }
        for ((plane, written), (a, b)) in planes
            .iter_mut()
            .zip(&mut written)
            .zip(a.into_iter().zip(b))
        {
            let (_, output, stride) = &mut **plane;
            let at = row as usize * *stride + col as usize;
            let (Some(out_stride), Some(output)) = (
                output_stride(*stride),
                output
                    .get_mut(at..)
                    .filter(|output| (W - 1) * *stride + W <= output.len()),
            ) else {
                continue;
            };
            store_average!(t, W, [a, b], forward, output, out_stride);
            written[index / 64 % 4] |= 1 << (index % 64);
        }
    }
    written
}

#[expect(clippy::inline_always, reason = "one bounds check per window")]
#[inline(always)]
pub(in crate::subpel_mc::eight_bit) fn rows_of<'a, const C: bool>(
    source: &'a [u8],
    reads: &Reads,
    rows: usize,
) -> Option<[&'a [u8; 16]; 16]> {
    let stride = reads.stride as usize;
    if C {
        let offsets = reads.rows.as_ref()?.get(..rows)?;
        let low = reads.base as usize + *offsets.first()? as usize;
        let span = (reads.base as usize + *offsets.last()? as usize).checked_sub(low)?;
        let window = source.get(low..)?.get(..span + 16)?;
        let mut out = [&[0u8; 16]; 16];
        for (slot, &row) in out.iter_mut().zip(offsets) {
            let at = (reads.base as usize + row as usize)
                .wrapping_sub(low)
                .min(span);
            *slot = window.get(at..)?.first_chunk::<16>()?;
        }
        let last = out[rows - 1];
        for slot in &mut out[rows..] {
            *slot = last;
        }
        return Some(out);
    }
    if stride < 16 {
        return None;
    }
    let base = reads.base as usize;
    let end = (rows - 1) * stride;
    let window = source.get(base..base + end + 16)?;
    let (body, last) = window.split_at_checked(end)?;
    let mut out = [last.first_chunk::<16>()?; 16];
    for (slot, row) in out.iter_mut().zip(body.chunks_exact(stride)) {
        *slot = row.first_chunk::<16>()?;
    }
    Some(out)
}

#[inline]
#[target_feature(enable = "avx2")]
fn gather_mask<const W: usize>(reads: &Reads) -> __m256i {
    let lanes = if W == 4 {
        _mm_set_epi64x(0x0706_0504_0302_0100, 0x0706_0504_0302_0100)
    } else {
        _mm_set_epi64x(0x0f0e_0d0c_0b0a_0908, 0x0706_0504_0302_0100)
    };
    let limit = if W == 4 {
        reads.high.min(7)
    } else {
        reads.high
    };
    let lanes = _mm_min_epi8(
        _mm_max_epi8(
            _mm_add_epi8(lanes, _mm_set1_epi8(reads.start)),
            _mm_setzero_si128(),
        ),
        _mm_set1_epi8(limit),
    );
    let halves = if W == 4 {
        _mm_set_epi64x(0x0808_0808_0808_0808, 0)
    } else {
        _mm_setzero_si128()
    };
    _mm256_broadcastsi128_si256(_mm_add_epi8(lanes, halves))
}

#[inline(never)]
#[target_feature(enable = "avx2")]
fn predict_fast<
    const W: usize,
    const G: usize,
    const H: usize,
    const V: usize,
    const PUT: bool,
    const C: bool,
>(
    t: Avx2,
    source: &[u8],
    reads: &Reads,
    (horizontal, vertical): (&Taps, &Taps),
) -> [__m256i; G] {
    let per = 16 / W;
    let rows = W + 2 * V - 1;
    let zero = _mm256_setzero_si256();
    let Some(rows_of) = rows_of::<C>(source, reads, rows) else {
        return [zero; G];
    };
    let gather = if C { gather_mask::<W>(reads) } else { zero };
    let filter = Horizontal::new::<W, H>(t, horizontal);
    let mut lines = [zero; 8];
    for (group, line) in lines.iter_mut().enumerate().take(rows.div_ceil(per)) {
        let row = group * per;
        let bytes = if W == 4 {
            let load = |r: usize| {
                rows_of[r]
                    .first_chunk::<8>()
                    .map_or(0, |b| i64::from_le_bytes(*b))
            };
            _mm256_set_epi64x(load(row + 3), load(row + 2), load(row + 1), load(row))
        } else {
            _mm256_set_m128i(load16(t, rows_of[row + 1]), load16(t, rows_of[row]))
        };
        let bytes = if C {
            _mm256_shuffle_epi8(bytes, gather)
        } else {
            bytes
        };
        *line = _mm256_mulhrs_epi16(filter.sums::<H>(bytes), _mm256_set1_epi16(1 << 13));
    }
    let line_at = |row: usize| -> __m256i {
        let (index, offset) = (row / per, row % per);
        let first = lines[index.min(7)];
        if offset == 0 {
            return first;
        }
        let second = lines[(index + 1).min(7)];
        let middle = _mm256_permute2x128_si256::<0x21>(first, second);
        match (W, offset) {
            (8, _) | (_, 2) => middle,
            (_, 1) => _mm256_alignr_epi8::<8>(middle, first),
            _ => _mm256_alignr_epi8::<8>(second, middle),
        }
    };
    let weights: [__m256i; V] = core::array::from_fn(|p| _mm256_set1_epi32(vertical.words[p]));
    let bias = _mm256_set1_epi32(if PUT { 1 << 9 } else { 1 << 5 });
    let mut sums = [[bias; 2]; G];
    for row in 0..G + V - 1 {
        let (a, b) = (line_at(2 * row), line_at(2 * row + 1));
        let (low, high) = (_mm256_unpacklo_epi16(a, b), _mm256_unpackhi_epi16(a, b));
        for (group, acc) in sums.iter_mut().enumerate() {
            if let Some(&w) = row.checked_sub(group).and_then(|p| weights.get(p)) {
                acc[0] = _mm256_add_epi32(acc[0], _mm256_madd_epi16(low, w));
                acc[1] = _mm256_add_epi32(acc[1], _mm256_madd_epi16(high, w));
            }
        }
    }
    let mut out = [zero; G];
    for (dst, [low, high]) in out.iter_mut().zip(sums) {
        *dst = if PUT {
            _mm256_packs_epi32(_mm256_srai_epi32::<10>(low), _mm256_srai_epi32::<10>(high))
        } else {
            _mm256_packs_epi32(_mm256_srai_epi32::<6>(low), _mm256_srai_epi32::<6>(high))
        };
    }
    out
}

#[inline(never)]
#[target_feature(enable = "avx2")]
fn predict_one<const W: usize, const G: usize, const PUT: bool, const C: bool>(
    t: Avx2,
    source: &[u8],
    reads: &Reads,
    (horizontal, vertical): (&Taps, &Taps),
) -> [__m256i; G] {
    let (hc, vc) = (horizontal.count.min(W / 2), vertical.count.min(W / 2));
    let per = 16 / W;
    let rows = if vc > 0 { W + 2 * vc - 1 } else { W };
    let zero = _mm256_setzero_si256();
    let Some(rows_of) = rows_of::<C>(source, reads, rows) else {
        return [zero; G];
    };
    let gather = if C { gather_mask::<W>(reads) } else { zero };
    let load_group = |group: usize| {
        let row = group * per;
        let bytes = if W == 4 {
            let load = |r: usize| {
                rows_of[r]
                    .first_chunk::<8>()
                    .map_or(0, |b| i64::from_le_bytes(*b))
            };
            _mm256_set_epi64x(load(row + 3), load(row + 2), load(row + 1), load(row))
        } else {
            _mm256_set_m128i(load16(t, rows_of[row + 1]), load16(t, rows_of[row]))
        };
        if C {
            _mm256_shuffle_epi8(bytes, gather)
        } else {
            bytes
        }
    };
    let mut lines = [zero; 8];
    let n_groups = rows.div_ceil(per);
    macro_rules! run_h {
        ($h:literal) => {{
            let filter = Horizontal::new::<W, $h>(t, horizontal);
            let put1d = PUT && vc == 0;
            for (group, line) in lines.iter_mut().enumerate().take(n_groups) {
                let s = filter.sums::<$h>(load_group(group));
                *line = if put1d {
                    _mm256_srai_epi16::<6>(_mm256_add_epi16(s, _mm256_set1_epi16(34)))
                } else {
                    _mm256_mulhrs_epi16(s, _mm256_set1_epi16(1 << 13))
                };
            }
        }};
    }
    match hc {
        0 => {
            let narrow: __m256i = u8x32::load_array(t, NARROW_ROWS).into();
            for (group, line) in lines.iter_mut().enumerate().take(n_groups) {
                let b = load_group(group);
                *line = if W == 4 {
                    _mm256_shuffle_epi8(b, narrow)
                } else {
                    _mm256_unpacklo_epi8(b, zero)
                };
            }
        }
        1 => run_h!(1),
        2 => run_h!(2),
        3 if W == 8 => run_h!(3),
        _ if W == 8 => run_h!(4),
        _ => run_h!(2),
    }
    let mut out = [zero; G];
    if vc == 0 {
        for (dst, &line) in out.iter_mut().zip(&lines) {
            *dst = if hc > 0 || PUT {
                line
            } else {
                _mm256_slli_epi16::<4>(line)
            };
        }
        return out;
    }
    let line_at = |row: usize| -> __m256i {
        let (index, offset) = (row / per, row % per);
        let first = lines[index.min(7)];
        if offset == 0 {
            return first;
        }
        let second = lines[(index + 1).min(7)];
        let middle = _mm256_permute2x128_si256::<0x21>(first, second);
        match (W, offset) {
            (8, _) | (_, 2) => middle,
            (_, 1) => _mm256_alignr_epi8::<8>(middle, first),
            _ => _mm256_alignr_epi8::<8>(second, middle),
        }
    };
    let bias = _mm256_set1_epi32(match (hc > 0, PUT) {
        (true, true) => 1 << 9,
        (true, false) | (false, true) => 1 << 5,
        (false, false) => 1 << 1,
    });
    macro_rules! run_v {
        ($v:literal) => {{
            let weights: [__m256i; $v] =
                core::array::from_fn(|p| _mm256_set1_epi32(vertical.words[p]));
            let mut sums = [[bias; 2]; G];
            for row in 0..G + $v - 1 {
                let (a, b) = (line_at(2 * row), line_at(2 * row + 1));
                let (low, high) = (_mm256_unpacklo_epi16(a, b), _mm256_unpackhi_epi16(a, b));
                for (group, acc) in sums.iter_mut().enumerate() {
                    if let Some(&w) = row.checked_sub(group).and_then(|p| weights.get(p)) {
                        acc[0] = _mm256_add_epi32(acc[0], _mm256_madd_epi16(low, w));
                        acc[1] = _mm256_add_epi32(acc[1], _mm256_madd_epi16(high, w));
                    }
                }
            }
            for (dst, [low, high]) in out.iter_mut().zip(sums) {
                *dst = match (hc > 0, PUT) {
                    (true, true) => _mm256_packs_epi32(
                        _mm256_srai_epi32::<10>(low),
                        _mm256_srai_epi32::<10>(high),
                    ),
                    (true, false) | (false, true) => _mm256_packs_epi32(
                        _mm256_srai_epi32::<6>(low),
                        _mm256_srai_epi32::<6>(high),
                    ),
                    (false, false) => _mm256_packs_epi32(
                        _mm256_srai_epi32::<2>(low),
                        _mm256_srai_epi32::<2>(high),
                    ),
                };
            }
        }};
    }
    match vc {
        1 => run_v!(1),
        2 => run_v!(2),
        3 if W == 8 => run_v!(3),
        _ if W == 8 => run_v!(4),
        _ => run_v!(2),
    }
    out
}
