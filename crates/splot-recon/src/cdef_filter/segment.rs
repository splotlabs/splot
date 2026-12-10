// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Row segments of `CDEF_SEGMENT_BLOCKS` interior CDEF blocks, gathered once per plane, and the § 7.18.3 filters that read them.

mod byte_filter;
mod luma_bytes;
mod pair_bytes;

use super::*;
#[cfg(target_arch = "x86_64")]
use byte_filter::round_single_avx2;
use byte_filter::{
    QUAD_DIFFS, QUAD_REBASED, QUAD_SIGNED, cdef_filter_rows_u8_quad, cdef_filter_rows_wide8,
    cdef_quad_diffs_fit,
};
#[cfg(target_arch = "x86_64")]
use fearless_simd::Avx2;
use fearless_simd::{i8x16, i8x32, u8x32, u64x2, u64x4};
use luma_bytes::*;
use pair_bytes::*;

const TAP_REACH: usize = 2;
const LUMA_SEGMENT_AREA: usize = 8 * (CDEF_SEGMENT_BLOCKS - 1) + CDEF_SEGMENT_BLOCK_AREA;
const PAIR_SEGMENT_AREA: usize = 8 * (CDEF_SEGMENT_BLOCKS - 1) + CDEF_PAIR_SEGMENT_BLOCK_AREA;
const PAIR_ROWS: usize = 4 + 2 * TAP_REACH;
const PAIR_SPAN: usize = CDEF_PAIR_SEGMENT_STRIDE / 2;
const LUMA_BLOCK_BYTES: usize = CDEF_SEGMENT_BLOCK_AREA + 8;
const PAIR_BLOCK_BYTES: usize = CDEF_PAIR_SEGMENT_BLOCK_AREA + 8;

/// The tap rows of one luma row segment of `CDEF_SEGMENT_BLOCKS` 8x8 blocks at `CDEF_SEGMENT_STRIDE` lanes per row, and the least and greatest sample of each block's 12x12 window.
pub struct CdefLumaSegment {
    pad: [u16; LUMA_SEGMENT_AREA],
    bytes: [u8; LUMA_BYTES_AREA],
    has_bytes: bool,
    has_pad: bool,
    ranges: [[u16; 2]; CDEF_SEGMENT_BLOCKS],
}

impl Default for CdefLumaSegment {
    fn default() -> Self {
        Self {
            pad: [0; LUMA_SEGMENT_AREA],
            bytes: [0; LUMA_BYTES_AREA],
            has_bytes: false,
            has_pad: true,
            ranges: [[0; 2]; CDEF_SEGMENT_BLOCKS],
        }
    }
}

macro_rules! run_gather {
    ($backend:expr, $call:ident $(::<$($g:tt),*>)? ($($arg:expr),* $(,)?)) => {{
        #[cfg(target_arch = "x86_64")]
        let res = if let Some(avx2) = $backend.avx2_token() {
            splot_core::in_scope!(avx2, $call $(::<_, _, $($g),*>)? (avx2, MinPos, $($arg),*))
        } else {
            splot_core::with_simd!($backend, simd => $call $(::<_, _, $($g),*>)? (simd, Reduced, $($arg),*))
        };
        #[cfg(not(target_arch = "x86_64"))]
        let res = splot_core::with_simd!($backend, simd => $call $(::<_, _, $($g),*>)? (simd, Reduced, $($arg),*));
        res
    }};
}

impl CdefLumaSegment {
    #[cfg(test)]
    pub(crate) fn gather<T: crate::ReconSample>(
        &mut self,
        samples: &[T],
        width: usize,
        stride: usize,
        origin: (usize, usize),
    ) -> bool {
        self.gather_with(crate::test_backend(), samples, width, stride, origin)
    }

    /// Copies the tap rows of the segment whose first block starts at column `origin.0`, row `origin.1` of `samples` using `backend`.
    pub fn gather_with<T: crate::ReconSample>(
        &mut self,
        backend: SimdBackend,
        samples: &[T],
        width: usize,
        stride: usize,
        origin: (usize, usize),
    ) -> bool {
        let ranges = run_gather!(
            backend,
            gather_luma_with(
                samples,
                width,
                stride,
                (&mut self.pad, &mut self.bytes),
                origin
            )
        );
        self.ranges = ranges.unwrap_or([[0, u16::MAX]; CDEF_SEGMENT_BLOCKS]);
        self.has_bytes = ranges.is_some() && T::u8_slice(samples).is_some();
        self.has_pad = ranges.is_some();
        ranges.is_some()
    }

    /// Gathers 8-bit samples into the byte scratch alone using `backend`.
    #[inline]
    pub fn gather_bytes_with(
        &mut self,
        backend: SimdBackend,
        samples: &[u8],
        width: usize,
        stride: usize,
        origin: (usize, usize),
    ) -> bool {
        let ranges = run_gather!(
            backend,
            gather_luma_bytes_with(samples, width, stride, &mut self.bytes, origin)
        );
        self.ranges = ranges.unwrap_or([[0, u16::MAX]; CDEF_SEGMENT_BLOCKS]);
        self.has_bytes = ranges.is_some();
        self.has_pad = false;
        ranges.is_some()
    }

    #[inline]
    fn block_bytes(&self, block: usize) -> Option<&[u8; LUMA_BLOCK_BYTES]> {
        if !self.has_pad || !self.has_bytes || block >= CDEF_SEGMENT_BLOCKS {
            return None;
        }
        self.bytes.get(8 * block..)?.first_chunk()
    }

    #[inline]
    fn padded_block_bytes(&self, block: usize) -> Option<&[u8; LUMA_PADDED_BYTES]> {
        if self.has_pad || !self.has_bytes || block >= CDEF_SEGMENT_BLOCKS {
            return None;
        }
        self.bytes.get(LUMA_BYTE_BLOCK * block..)?.first_chunk()
    }

    /// The scratch from the first tap-reach lane of block `block` on, or `None` when `block` is not below `CDEF_SEGMENT_BLOCKS`.
    #[inline]
    pub fn block(&self, block: usize) -> Option<&[u16; CDEF_SEGMENT_BLOCK_AREA]> {
        if !self.has_pad {
            return None;
        }
        self.scratch(block)
    }

    #[inline]
    fn scratch(&self, block: usize) -> Option<&[u16; CDEF_SEGMENT_BLOCK_AREA]> {
        if block >= CDEF_SEGMENT_BLOCKS {
            return None;
        }
        self.pad.get(8 * block..)?.first_chunk()
    }

    /// The least and greatest sample of block `block`'s window.
    #[inline]
    pub fn range(&self, block: usize) -> Option<[u16; 2]> {
        self.ranges.get(block).copied()
    }
}

/// The tap rows of one row segment of both chroma planes, interleaved as for `cdef_filter_block_chroma_pair_with` at `CDEF_PAIR_SEGMENT_STRIDE` lanes per row, and for each 4x4 block the larger of its two planes' window ranges (greatest minus least sample).
pub struct CdefPairSegment {
    pad: [u16; PAIR_SEGMENT_AREA],
    bytes: [u8; PAIR_BYTES_AREA],
    has_bytes: bool,
    bytes_only: bool,
    ranges: [u16; CDEF_SEGMENT_BLOCKS],
}

impl Default for CdefPairSegment {
    fn default() -> Self {
        Self {
            pad: [0; PAIR_SEGMENT_AREA],
            bytes: [0; PAIR_BYTES_AREA],
            has_bytes: false,
            bytes_only: false,
            ranges: [0; CDEF_SEGMENT_BLOCKS],
        }
    }
}

impl CdefPairSegment {
    #[cfg(test)]
    pub(crate) fn gather<T: crate::ReconSample>(
        &mut self,
        u: &[T],
        v: &[T],
        width: usize,
        stride: usize,
        origin: (usize, usize),
    ) -> bool {
        self.gather_with(crate::test_backend(), u, v, width, stride, origin)
    }

    /// Gathers the two chroma planes `u` and `v` using `backend`.
    pub fn gather_with<T: crate::ReconSample>(
        &mut self,
        backend: SimdBackend,
        u: &[T],
        v: &[T],
        width: usize,
        stride: usize,
        origin: (usize, usize),
    ) -> bool {
        self.gather_with_mode::<T, false>(backend, u, v, width, stride, origin)
    }

    fn gather_with_mode<T: crate::ReconSample, const PACKED: bool>(
        &mut self,
        backend: SimdBackend,
        u: &[T],
        v: &[T],
        width: usize,
        stride: usize,
        origin: (usize, usize),
    ) -> bool {
        let ranges = run_gather!(
            backend,
            gather_pair_with::<T, PACKED>(
                u,
                v,
                width,
                stride,
                (&mut self.pad, &mut self.bytes),
                origin
            )
        );
        self.ranges = ranges.unwrap_or([u16::MAX; CDEF_SEGMENT_BLOCKS]);
        self.has_bytes = ranges.is_some() && (PACKED || T::u8_slice(u).is_some());
        self.bytes_only = PACKED;
        ranges.is_some()
    }

    #[inline]
    fn block_bytes(&self, block: usize) -> Option<&[u8; PAIR_BLOCK_BYTES]> {
        if self.bytes_only || !self.has_bytes || block >= CDEF_SEGMENT_BLOCKS {
            return None;
        }
        self.bytes.get(8 * block..)?.first_chunk()
    }

    /// `CdefLumaSegment::block` for the interleaved chroma pair.
    #[inline]
    pub fn block(&self, block: usize) -> Option<&[u16; CDEF_PAIR_SEGMENT_BLOCK_AREA]> {
        if self.bytes_only || block >= CDEF_SEGMENT_BLOCKS {
            return None;
        }
        self.pad.get(8 * block..)?.first_chunk()
    }

    /// The larger of block `block`'s two plane window ranges.
    #[inline]
    pub fn range(&self, block: usize) -> Option<u16> {
        self.ranges.get(block).copied()
    }
}

fn reach_rows<T>(
    samples: &[T],
    width: usize,
    stride: usize,
    (x0, y0): (usize, usize),
    (span, rows): (usize, usize),
) -> Option<&[T]> {
    let left = x0.checked_sub(TAP_REACH)?;
    if stride < width || left.checked_add(span)? > width {
        return None;
    }
    let first = y0
        .checked_sub(TAP_REACH)?
        .checked_mul(stride)?
        .checked_add(left)?;
    let len = (rows - 1).checked_mul(stride)?.checked_add(span)?;
    samples.get(first..)?.get(..len)
}

trait LaneBounds<S: SimdToken>: Copy {
    fn bounds(self, simd: S, min: u16x8<S>, max: u16x8<S>) -> [u16; 2];
}

#[derive(Clone, Copy)]
struct Reduced;

impl<S: SimdToken> LaneBounds<S> for Reduced {
    #[expect(clippy::inline_always, reason = "measured CDEF gather hot path")]
    #[inline(always)]
    fn bounds(self, _simd: S, min: u16x8<S>, max: u16x8<S>) -> [u16; 2] {
        [min.reduce_min(), max.reduce_max()]
    }
}

#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy)]
struct MinPos;

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    #[inline(always)]
    fn minpos_bounds(t: Avx2, min: u16x8<Avx2>, max: u16x8<Avx2>) -> [u16; 2] {
        use core::arch::x86_64::{
            _mm_cvtsi128_si32, _mm_minpos_epu16, _mm_set1_epi16, _mm_xor_si128,
        };
        let _ = t;
        let least = _mm_cvtsi128_si32(_mm_minpos_epu16(min.into())) as u16;
        let flipped = _mm_xor_si128(max.into(), _mm_set1_epi16(-1));
        let greatest = !(_mm_cvtsi128_si32(_mm_minpos_epu16(flipped)) as u16);
        [least, greatest]
    }
);

#[cfg(target_arch = "x86_64")]
impl LaneBounds<Avx2> for MinPos {
    #[expect(clippy::inline_always, reason = "measured CDEF gather hot path")]
    #[inline(always)]
    fn bounds(self, simd: Avx2, min: u16x8<Avx2>, max: u16x8<Avx2>) -> [u16; 2] {
        minpos_bounds(simd, min, max)
    }
}

#[expect(clippy::inline_always, reason = "measured CDEF gather hot path")]
#[inline(always)]
fn window_bounds<S: SimdToken, R: LaneBounds<S>>(
    simd: S,
    reduce: R,
    (min, max): (u16x8<S>, u16x8<S>),
    (next_min, next_max): (u16x8<S>, u16x8<S>),
) -> [u16; 2] {
    let high = u16x8::from_slice(simd, &[0, 0, 0, 0, u16::MAX, u16::MAX, u16::MAX, u16::MAX]);
    reduce.bounds(simd, min.min(next_min | high), max.max(next_max & !high))
}

#[inline(always)]
fn gather_luma_with<S: SimdToken, R: LaneBounds<S>, T: crate::ReconSample>(
    simd: S,
    reduce: R,
    samples: &[T],
    width: usize,
    stride: usize,
    (pad, bytes): (&mut [u16; LUMA_SEGMENT_AREA], &mut [u8; LUMA_BYTES_AREA]),
    origin: (usize, usize),
) -> Option<[[u16; 2]; CDEF_SEGMENT_BLOCKS]> {
    const STARTS: [usize; 5] = [0, 8, 16, 24, CDEF_SEGMENT_STRIDE - 8];
    const { assert!(CDEF_SEGMENT_BLOCKS == 4 && CDEF_SEGMENT_STRIDE == 36) };
    let rows = reach_rows(samples, width, stride, origin, (CDEF_SEGMENT_STRIDE, 12))?;
    let mut min = [u16x8::splat(simd, u16::MAX); 5];
    let mut max = [u16x8::splat(simd, 0); 5];
    for row in 0..12 {
        let src = rows
            .get(row * stride..)?
            .first_chunk::<CDEF_SEGMENT_STRIDE>()?;
        let dst = pad
            .get_mut(row * CDEF_SEGMENT_STRIDE..)?
            .first_chunk_mut::<CDEF_SEGMENT_STRIDE>()?;
        let chunks = if let Some(src) = T::u8_slice(src) {
            let (head, tail) = (
                u8x32::from_slice(simd, &src[..32]),
                u8x32::from_slice(simd, &src[4..36]),
            );
            let bias = u8x32::splat(simd, 0x80);
            let row_bytes = bytes
                .get_mut(row * CDEF_SEGMENT_STRIDE..)?
                .first_chunk_mut::<CDEF_SEGMENT_STRIDE>()?;
            (head ^ bias).store_slice(&mut row_bytes[..32]);
            (tail ^ bias).store_slice(&mut row_bytes[4..]);
            byte_eighths(simd, head, tail)
        } else {
            let src = T::u16_slice(src)?;
            STARTS.map(|start| u16x8::from_slice(simd, &src[start..start + 8]))
        };
        for (chunk, (start, lanes)) in STARTS.into_iter().zip(chunks).enumerate() {
            lanes.store_slice(&mut dst[start..start + 8]);
            min[chunk] = min[chunk].min(lanes);
            max[chunk] = max[chunk].max(lanes);
        }
    }
    Some(segment_bounds(simd, reduce, min, max))
}

#[expect(clippy::inline_always, reason = "measured CDEF gather hot path")]
#[inline(always)]
fn byte_eighths<S: SimdToken>(simd: S, head: u8x32<S>, tail: u8x32<S>) -> [u16x8<S>; 5] {
    let (first, second) = simd.widen_u8x32(head);
    let ((a, b), (c, d)) = (simd.split_u16x16(first), simd.split_u16x16(second));
    [a, b, c, d, simd.split_u16x16(simd.widen_u8x32(tail).1).1]
}

#[expect(clippy::inline_always, reason = "measured CDEF gather hot path")]
#[inline(always)]
fn segment_bounds<S: SimdToken, R: LaneBounds<S>>(
    simd: S,
    reduce: R,
    min: [u16x8<S>; 5],
    max: [u16x8<S>; 5],
) -> [[u16; 2]; CDEF_SEGMENT_BLOCKS] {
    let tail = (
        simd.slide_u16x8::<4>(min[4], min[4]),
        simd.slide_u16x8::<4>(max[4], max[4]),
    );
    [
        window_bounds(simd, reduce, (min[0], max[0]), (min[1], max[1])),
        window_bounds(simd, reduce, (min[1], max[1]), (min[2], max[2])),
        window_bounds(simd, reduce, (min[2], max[2]), (min[3], max[3])),
        window_bounds(simd, reduce, (min[3], max[3]), tail),
    ]
}

#[expect(clippy::inline_always, reason = "measured CDEF gather hot path")]
#[inline(always)]
#[expect(clippy::too_many_arguments)]
fn gather_pair_with<S: SimdToken, R: LaneBounds<S>, T: crate::ReconSample, const PACKED: bool>(
    simd: S,
    reduce: R,
    u_samples: &[T],
    v_samples: &[T],
    width: usize,
    stride: usize,
    (pad, bytes): (&mut [u16; PAIR_SEGMENT_AREA], &mut [u8; PAIR_BYTES_AREA]),
    origin: (usize, usize),
) -> Option<[u16; CDEF_SEGMENT_BLOCKS]> {
    const { assert!(CDEF_SEGMENT_BLOCKS == 4 && PAIR_SPAN == 20) };
    let u_rows = reach_rows(u_samples, width, stride, origin, (PAIR_SPAN, PAIR_ROWS))?;
    let v_rows = reach_rows(v_samples, width, stride, origin, (PAIR_SPAN, PAIR_ROWS))?;
    if let (Some(u_rows), Some(v_rows)) = (T::u8_slice(u_rows), T::u8_slice(v_rows)) {
        let bias = u8x16::splat(simd, 0x80);
        let mut min = [[u8x16::splat(simd, u8::MAX); 2]; 2];
        let mut max = [[u8x16::splat(simd, 0); 2]; 2];
        for row in 0..PAIR_ROWS {
            let rows = [u_rows, v_rows].map(|rows| rows.get(row * stride..)?.get(..PAIR_SPAN));
            let [Some(u_row), Some(v_row)] = rows else {
                return None;
            };
            for (half, start) in [0, PAIR_SPAN - 16].into_iter().enumerate() {
                let planes =
                    [u_row, v_row].map(|row| u8x16::from_slice(simd, &row[start..start + 16]));
                for plane in 0..2 {
                    min[plane][half] = min[plane][half].min(planes[plane]);
                    max[plane][half] = max[plane][half].max(planes[plane]);
                }
                let pairs = [
                    simd.zip_low_u8x16(planes[0], planes[1]),
                    simd.zip_high_u8x16(planes[0], planes[1]),
                ];
                for (index, pair) in pairs.into_iter().enumerate() {
                    let at = if PACKED {
                        let block = 2 * index + half;
                        block * PAIR_BYTE_BLOCK + row * LUMA_BYTE_STRIDE
                    } else {
                        row * CDEF_PAIR_SEGMENT_STRIDE + 2 * start + 16 * index
                    };
                    (pair ^ bias).store_slice(&mut bytes[at..at + 16]);
                    if !PACKED {
                        widen_u8(simd, pair).store_slice(&mut pad[at..at + 16]);
                    }
                }
            }
        }
        let chunks = |[head, tail]: [u8x16<S>; 2]| {
            let (first, second) = simd.split_u16x16(widen_u8(simd, head));
            [first, second, simd.split_u16x16(widen_u8(simd, tail)).1]
        };
        return Some(pair_ranges(simd, reduce, min.map(chunks), max.map(chunks)));
    }
    let (u_rows, v_rows) = (T::u16_slice(u_rows)?, T::u16_slice(v_rows)?);
    let mut min = [[u16x8::splat(simd, u16::MAX); 3]; 2];
    let mut max = [[u16x8::splat(simd, 0); 3]; 2];
    for row in 0..PAIR_ROWS {
        let u_row = u_rows.get(row * stride..)?.first_chunk::<PAIR_SPAN>()?;
        let v_row = v_rows.get(row * stride..)?.first_chunk::<PAIR_SPAN>()?;
        let lanes = pad
            .get_mut(row * CDEF_PAIR_SEGMENT_STRIDE..)?
            .first_chunk_mut::<CDEF_PAIR_SEGMENT_STRIDE>()?;
        let planes = [pair_eighths(simd, u_row), pair_eighths(simd, v_row)];
        for (chunk, start) in [0, 8, PAIR_SPAN - 8].into_iter().enumerate() {
            for plane in 0..2 {
                min[plane][chunk] = min[plane][chunk].min(planes[plane][chunk]);
                max[plane][chunk] = max[plane][chunk].max(planes[plane][chunk]);
            }
            let (u, v) = (planes[0][chunk], planes[1][chunk]);
            simd.zip_low_u16x8(u, v)
                .store_slice(&mut lanes[2 * start..2 * start + 8]);
            simd.zip_high_u16x8(u, v)
                .store_slice(&mut lanes[2 * start + 8..2 * start + 16]);
        }
    }
    Some(pair_ranges(simd, reduce, min, max))
}

#[expect(clippy::inline_always, reason = "measured CDEF gather hot path")]
#[inline(always)]
fn pair_ranges<S: SimdToken, R: LaneBounds<S>>(
    simd: S,
    reduce: R,
    min: [[u16x8<S>; 3]; 2],
    max: [[u16x8<S>; 3]; 2],
) -> [u16; CDEF_SEGMENT_BLOCKS] {
    splot_core::in_scope!(simd, {
        let range = {
            #[inline(always)]
            |plane: usize, block: usize| {
                let pick = {
                    #[inline(always)]
                    |[first, second, third]: [u16x8<S>; 3]| match block {
                        0 => first,
                        1 => simd.slide_u16x8::<4>(first, second),
                        2 => second,
                        _ => third,
                    }
                };
                let [least, greatest] = reduce.bounds(simd, pick(min[plane]), pick(max[plane]));
                greatest - least
            }
        };
        let block = {
            #[inline(always)]
            |block: usize| range(0, block).max(range(1, block))
        };
        [block(0), block(1), block(2), block(3)]
    })
}

#[expect(clippy::inline_always, reason = "measured CDEF gather hot path")]
#[inline(always)]
fn pair_eighths<S: SimdToken>(simd: S, row: &[u16; PAIR_SPAN]) -> [u16x8<S>; 3] {
    let eighth = |start: usize| u16x8::from_slice(simd, &row[start..start + 8]);
    [eighth(0), eighth(8), eighth(PAIR_SPAN - 8)]
}

#[cfg(test)]
pub(crate) fn cdef_filter_block_chroma_pair_segment(
    segment: &CdefPairSegment,
    block: usize,
    filter: &CdefBlockFilter,
    out: &mut [u16; CDEF_PAIR_OUTPUT],
) -> bool {
    let (Some(pad), Some(range)) = (segment.block(block), segment.range(block)) else {
        return false;
    };
    let bytes = segment.block_bytes(block);
    let plan = &CdefFilterPlan::new(*filter);
    let backend = crate::test_backend();
    #[cfg(target_arch = "x86_64")]
    if let Some(avx2) = backend.avx2_token() {
        return pair_segment_with(avx2, InLane, (pad, bytes), range, plan, out);
    }
    splot_core::with_simd!(backend, simd => pair_segment_with(
        simd,
        Ordered,
        (pad, bytes),
        range,
        plan,
        out,
    ))
}

#[inline(always)]
fn pair_segment_with<S: SimdToken, Q: QuadLanes<S>>(
    simd: S,
    quads: Q,
    (pad, bytes): (
        &[u16; CDEF_PAIR_SEGMENT_BLOCK_AREA],
        Option<&[u8; PAIR_BLOCK_BYTES]>,
    ),
    range: u16,
    plan: &CdefFilterPlan,
    out: &mut [u16; CDEF_PAIR_OUTPUT],
) -> bool {
    const SPAN: usize = 3 * CDEF_PAIR_SEGMENT_STRIDE + 8;
    const AREA: usize = CDEF_PAIR_SEGMENT_BLOCK_AREA;
    const SPAN8: usize = SPAN + 8;
    const AREA8: usize = PAIR_BLOCK_BYTES;
    const STRIDE: usize = CDEF_PAIR_SEGMENT_STRIDE;
    let starts = &CDEF_PAIR_SEGMENT_TAP_STARTS;
    let filter = &plan.filter;
    let args = (pad, 4, filter, starts, &mut out[..], 8);
    macro_rules! copy {
        () => {
            cdef_copy_centre_rows::<S, 8, STRIDE, 4, 4, AREA, _>(simd, pad, 4, out, 8)
        };
    }
    macro_rules! clamped {
        ($clamp:literal) => {
            cdef_by_families!(
                filter,
                cdef_filter_rows_clamped::<S, _, 8, STRIDE, 4, 4, SPAN, AREA, $clamp>(simd, args),
                copy!()
            )
            .is_some()
        };
    }
    match plan.mode(i32::from(range)) {
        CDEF_LINEAR => return clamped!(false),
        CDEF_CLAMPED => return clamped!(true),
        _ => {}
    }
    if let (Some(bytes), true) = (bytes, plan.wide8) {
        return cdef_by_families!(
            filter,
            cdef_filter_rows_wide8::<S, Q, _, STRIDE, 4, 4, SPAN8, AREA8, CDEF_GENERAL>(
                simd,
                quads,
                (bytes, plan, starts),
                (out, 8)
            ),
            copy!()
        )
        .is_some();
    }
    if Q::QUAD && plan.quad_diffs {
        return cdef_by_families!(
            filter,
            cdef_filter_rows_u8_quad::<S, Q, _, STRIDE, 4, 4, SPAN, AREA, QUAD_DIFFS>(
                simd,
                quads,
                (pad, plan, 0, starts),
                (out, 8)
            ),
            copy!()
        )
        .is_some();
    }
    cdef_filter_block_rows::<S, _, 8, false, STRIDE, 4, 4, SPAN, AREA>(simd, args, plan.i8_diffs)
        .is_some()
}

#[inline]
fn cdef_wide8_fits(filter: &CdefBlockFilter) -> bool {
    cdef_i8_diffs_fit(filter) && filter.pri_str <= 21 && filter.sec_str <= 10
}

trait QuadLanes<S: SimdToken>: Copy {
    const ROWS: [usize; 4];
    const QUAD: bool;
    fn narrow(self, simd: S, pairs: [i16x16<S>; 2]) -> i8x32<S>;
    fn pack(self, simd: S, pairs: [u16x16<S>; 2]) -> u8x32<S>;
    fn widen(self, simd: S, lanes: i8x32<S>) -> [i16x16<S>; 2];
    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn round_single(self, simd: S, taps: i8x32<S>, scale: i16) -> i8x32<S> {
        self.narrow(simd, {
            let [low, high] = self.widen(simd, taps);
            [cdef_round(low * scale), cdef_round(high * scale)]
        })
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn padded_rows(self, simd: S, a: u64x4<S>, b: u64x4<S>) -> i8x32<S> {
        simd.unzip_low_u64x4(a, b).bitcast()
    }
    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn direction(self, simd: S, rows: [i16x8<S>; 8]) -> (usize, i32) {
        cdef_direction_rows(simd, rows)
    }
    fn clamp(self, simd: S, diff: i8x32<S>, magnitude: u8x32<S>, clip: u8x32<S>) -> i8x32<S>;
}

#[derive(Clone, Copy)]
struct Ordered;

impl<S: SimdToken> QuadLanes<S> for Ordered {
    const ROWS: [usize; 4] = [0, 1, 2, 3];
    const QUAD: bool = false;

    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn narrow(self, simd: S, [low, high]: [i16x16<S>; 2]) -> i8x32<S> {
        simd.saturating_narrow_i16x16(low, high)
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn pack(self, simd: S, [low, high]: [u16x16<S>; 2]) -> u8x32<S> {
        simd.narrow_u16x16(low, high)
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn widen(self, simd: S, lanes: i8x32<S>) -> [i16x16<S>; 2] {
        let (low, high) = simd.widen_i8x32(lanes);
        [low, high]
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn clamp(self, _simd: S, diff: i8x32<S>, _magnitude: u8x32<S>, clip: u8x32<S>) -> i8x32<S> {
        let clip = clip.bitcast::<i8x32<S>>();
        diff.min(clip).max(-clip)
    }
}

#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy)]
struct InLane;

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    #[inline(always)]
    fn unpack_padded_rows(t: Avx2, a: u64x4<Avx2>, b: u64x4<Avx2>) -> i8x32<Avx2> {
        core::arch::x86_64::_mm256_unpacklo_epi64(a.into(), b.into()).simd_into(t)
    }
);

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    #[inline(always)]
    fn pack_quad(t: Avx2, low: i16x16<Avx2>, high: i16x16<Avx2>) -> i8x32<Avx2> {
        core::arch::x86_64::_mm256_packs_epi16(low.into(), high.into()).simd_into(t)
    }
);

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    #[inline(always)]
    fn pack_unsigned_quad(t: Avx2, low: u16x16<Avx2>, high: u16x16<Avx2>) -> u8x32<Avx2> {
        core::arch::x86_64::_mm256_packus_epi16(low.into(), high.into()).simd_into(t)
    }
);

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    #[inline(always)]
    fn unpack_quad(t: Avx2, lanes: i8x32<Avx2>) -> [i16x16<Avx2>; 2] {
        use core::arch::x86_64::{
            _mm256_cmpgt_epi8, _mm256_setzero_si256, _mm256_unpackhi_epi8, _mm256_unpacklo_epi8,
        };
        let lanes = lanes.into();
        let sign = _mm256_cmpgt_epi8(_mm256_setzero_si256(), lanes);
        [
            _mm256_unpacklo_epi8(lanes, sign).simd_into(t),
            _mm256_unpackhi_epi8(lanes, sign).simd_into(t),
        ]
    }
);

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    #[inline(always)]
    fn signed_min(
        t: Avx2,
        diff: i8x32<Avx2>,
        magnitude: u8x32<Avx2>,
        clip: u8x32<Avx2>,
    ) -> i8x32<Avx2> {
        use core::arch::x86_64::{_mm256_min_epu8, _mm256_sign_epi8};
        _mm256_sign_epi8(_mm256_min_epu8(magnitude.into(), clip.into()), diff.into()).simd_into(t)
    }
);

#[cfg(target_arch = "x86_64")]
impl QuadLanes<Avx2> for InLane {
    const ROWS: [usize; 4] = [0, 2, 1, 3];
    const QUAD: bool = true;

    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn narrow(self, simd: Avx2, [low, high]: [i16x16<Avx2>; 2]) -> i8x32<Avx2> {
        pack_quad(simd, low, high)
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn pack(self, simd: Avx2, [low, high]: [u16x16<Avx2>; 2]) -> u8x32<Avx2> {
        pack_unsigned_quad(simd, low, high)
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn widen(self, simd: Avx2, lanes: i8x32<Avx2>) -> [i16x16<Avx2>; 2] {
        unpack_quad(simd, lanes)
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn round_single(self, simd: Avx2, taps: i8x32<Avx2>, scale: i16) -> i8x32<Avx2> {
        round_single_avx2(simd, taps, scale)
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn padded_rows(self, simd: Avx2, a: u64x4<Avx2>, b: u64x4<Avx2>) -> i8x32<Avx2> {
        unpack_padded_rows(simd, a, b)
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn direction(self, simd: Avx2, rows: [i16x8<Avx2>; 8]) -> (usize, i32) {
        cdef_direction_avx2(simd, rows)
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn clamp(
        self,
        simd: Avx2,
        diff: i8x32<Avx2>,
        magnitude: u8x32<Avx2>,
        clip: u8x32<Avx2>,
    ) -> i8x32<Avx2> {
        signed_min(simd, diff, magnitude, clip)
    }
}

#[cfg(test)]
pub(crate) fn cdef_filter_block_segment<T: crate::ReconSample>(
    segment: &CdefLumaSegment,
    block: usize,
    filter: &CdefBlockFilter,
    use_range: bool,
    out: &mut [T],
    out_stride: usize,
) -> bool {
    let (Some(pad), Some(range)) = (segment.block(block), segment.range(block)) else {
        return false;
    };
    let end = out_stride
        .checked_mul(7)
        .and_then(|rows| rows.checked_add(8));
    if out_stride < 8 || end.is_none_or(|end| out.len() < end) {
        return false;
    }
    let range = use_range.then_some(range);
    let pad = (pad, segment.block_bytes(block));
    let plan = &CdefFilterPlan::new(*filter);
    let backend = crate::test_backend();
    #[cfg(target_arch = "x86_64")]
    if let Some(avx2) = backend.avx2_token() {
        return luma_segment_with(avx2, InLane, pad, range, plan, (out, out_stride));
    }
    splot_core::with_simd!(backend, simd => luma_segment_with(
        simd,
        Ordered,
        pad,
        range,
        plan,
        (out, out_stride),
    ))
}

#[inline(always)]
fn luma_segment_with<S: SimdToken, Q: QuadLanes<S>, T: crate::ReconSample>(
    simd: S,
    quads: Q,
    (pad, bytes): (
        &[u16; CDEF_SEGMENT_BLOCK_AREA],
        Option<&[u8; LUMA_BLOCK_BYTES]>,
    ),
    range: Option<[u16; 2]>,
    plan: &CdefFilterPlan,
    (out, out_stride): (&mut [T], usize),
) -> bool {
    const SPAN: usize = 7 * CDEF_SEGMENT_STRIDE + 8;
    const AREA: usize = CDEF_SEGMENT_BLOCK_AREA;
    const SPAN8: usize = SPAN + 8;
    const AREA8: usize = LUMA_BLOCK_BYTES;
    const STRIDE: usize = CDEF_SEGMENT_STRIDE;
    let starts = &CDEF_SEGMENT_TAP_STARTS;
    let filter = &plan.filter;
    let args = (pad, 8, filter, starts, &mut *out, out_stride);
    let Some([base, max]) = range else {
        return cdef_filter_block_rows::<S, _, 8, false, STRIDE, 2, 8, SPAN, AREA>(
            simd,
            args,
            plan.i8_diffs,
        )
        .is_some();
    };
    let range = i32::from(max) - i32::from(base);
    macro_rules! copy {
        () => {
            cdef_copy_centre_rows::<S, 8, STRIDE, 2, 8, AREA, _>(simd, pad, 8, out, out_stride)
        };
    }
    macro_rules! clamped {
        ($clamp:literal) => {
            cdef_by_families!(
                filter,
                cdef_filter_rows_clamped::<S, _, 8, STRIDE, 2, 8, SPAN, AREA, $clamp>(simd, args),
                copy!()
            )
            .is_some()
        };
    }
    match plan.mode(range) {
        CDEF_LINEAR => return clamped!(false),
        CDEF_CLAMPED => return clamped!(true),
        _ => {}
    }
    if let (Some(bytes), true) = (bytes, plan.wide8) {
        return cdef_by_families!(
            filter,
            cdef_filter_rows_wide8::<S, Q, _, STRIDE, 2, 8, SPAN8, AREA8, CDEF_GENERAL>(
                simd,
                quads,
                (bytes, plan, starts),
                (out, out_stride)
            ),
            copy!()
        )
        .is_some();
    }
    macro_rules! quad {
        ($mode:ident, $base:expr) => {
            cdef_by_families!(
                filter,
                cdef_filter_rows_u8_quad::<S, Q, _, STRIDE, 2, 8, SPAN, AREA, $mode>(
                    simd,
                    quads,
                    (pad, plan, $base, starts),
                    (out, out_stride)
                ),
                copy!()
            )
            .is_some()
        };
    }
    if range <= 255 && plan.u8_lanes {
        if !Q::QUAD || filter.sec_str >= 32 {
            return cdef_by_families!(
                filter,
                cdef_filter_rows_8bit::<S, _, 8, STRIDE, 2, 8, SPAN, AREA>(simd, args, base),
                copy!()
            )
            .is_some();
        }
        return if range <= 127 {
            quad!(QUAD_SIGNED, base)
        } else {
            quad!(QUAD_REBASED, base)
        };
    }
    if Q::QUAD && plan.quad_diffs {
        return quad!(QUAD_DIFFS, 0);
    }
    cdef_filter_block_rows::<S, _, 8, false, STRIDE, 2, 8, SPAN, AREA>(simd, args, plan.i8_diffs)
        .is_some()
}

#[inline(always)]
fn luma_wide8_with<S: SimdToken, Q: QuadLanes<S>, T: crate::ReconSample>(
    simd: S,
    quads: Q,
    bytes: Option<&[u8; LUMA_PADDED_BYTES]>,
    range: i32,
    plan: &CdefFilterPlan,
    out: (&mut [T], usize),
) -> bool {
    const STRIDE: usize = LUMA_BYTE_STRIDE;
    const SPAN8: usize = LUMA_BYTE_SPAN;
    const AREA8: usize = LUMA_PADDED_BYTES;
    let (Some(bytes), true) = (bytes, plan.wide8) else {
        return false;
    };
    let filter = &plan.filter;
    let inputs = (bytes, plan, &LUMA_BYTE_STARTS);
    macro_rules! run {
        ($mode:ident) => {
            cdef_by_families!(
                filter,
                cdef_filter_rows_wide8::<S, Q, _, STRIDE, 2, 8, SPAN8, AREA8, $mode>(
                    simd, quads, inputs, out
                ),
                Some(())
            )
        };
    }
    match plan.mode(range) {
        CDEF_LINEAR => run!(CDEF_LINEAR),
        CDEF_CLAMPED => run!(CDEF_CLAMPED),
        _ => run!(CDEF_GENERAL),
    }
    .is_some()
}

/// A 64x64 unit's § 7.18.1 strengths and damping as signalled, `BitDepth - 8`, and the `Cdef_Uv_DirSubsamplingX` row.
#[derive(Clone, Copy, Debug)]
pub struct CdefStrengths {
    /// `cdef_y_pri_strength`.
    pub y_pri: i32,
    /// `cdef_y_sec_strength`.
    pub y_sec: i32,
    /// `cdef_uv_pri_strength`.
    pub uv_pri: i32,
    /// `cdef_uv_sec_strength`.
    pub uv_sec: i32,
    /// `CdefDamping`.
    pub damping: i32,
    /// `BitDepth - 8`.
    pub coeff_shift: u32,
    /// The chroma direction of each luma `yDir`.
    pub uv_dir: [usize; 8],
}

impl CdefStrengths {
    /// The § 7.18.1 luma and chroma filters of a block whose § 7.18.2 direction is `y_dir` with variance `var`.
    #[inline]
    pub fn filters(&self, y_dir: usize, var: i32) -> [CdefBlockFilter; 2] {
        let shift = self.coeff_shift;
        let pri_base = self.y_pri << shift;
        let uv_pri = self.uv_pri << shift;
        let var_str = (var >> 6).checked_ilog2().unwrap_or(0).min(12) as i32;
        let damping = self.damping + shift as i32;
        [
            CdefBlockFilter {
                pri_str: if var != 0 {
                    (pri_base * (4 + var_str) + 8) >> 4
                } else {
                    0
                },
                sec_str: self.y_sec << shift,
                damping,
                dir: if pri_base == 0 { 0 } else { y_dir },
                coeff_shift: shift,
            },
            CdefBlockFilter {
                pri_str: uv_pri,
                sec_str: self.uv_sec << shift,
                damping: damping - 1,
                dir: if uv_pri == 0 {
                    0
                } else {
                    self.uv_dir[y_dir & 7]
                },
                coeff_shift: shift,
            },
        ]
    }
}

#[derive(Clone, Copy, Debug)]
struct CdefFilterPlan {
    filter: CdefBlockFilter,
    adj: [i32; 2],
    linear_max: i32,
    clamped_max: i32,
    wide8: bool,
    u8_lanes: bool,
    i8_diffs: bool,
    quad_diffs: bool,
}

impl CdefFilterPlan {
    fn new(filter: CdefBlockFilter) -> Self {
        let (mut linear_max, mut clamped_max) = (i32::MAX, i32::MAX);
        let adj = [filter.pri_str, filter.sec_str]
            .map(|strength| constrain_damping_adj(strength, filter.damping));
        for (strength, adj) in [filter.pri_str, filter.sec_str].into_iter().zip(adj) {
            if strength == 0 {
                continue;
            }
            let mut linear = strength.max(-1);
            while linear >= 0 && linear + shr_or_zero(linear, adj) > strength {
                linear -= 1;
            }
            let clamped = match (strength > 0, u32::try_from(adj)) {
                (false, _) => -1,
                (true, Ok(adj @ 0..31)) => (1 << adj) - 1,
                (true, _) => i32::MAX,
            };
            linear_max = linear_max.min(linear);
            clamped_max = clamped_max.min(clamped);
        }
        Self {
            filter,
            adj,
            linear_max,
            clamped_max,
            wide8: cdef_wide8_fits(&filter),
            u8_lanes: cdef_u8_lanes_fit(&filter),
            i8_diffs: cdef_i8_diffs_fit(&filter),
            quad_diffs: cdef_quad_diffs_fit(&filter),
        }
    }

    #[expect(clippy::inline_always, reason = "measured CDEF per-block hot path")]
    #[inline(always)]
    fn mode(&self, range: i32) -> u8 {
        if range <= self.linear_max {
            CDEF_LINEAR
        } else if range <= self.clamped_max {
            CDEF_CLAMPED
        } else {
            CDEF_GENERAL
        }
    }
}

/// The filters `CdefStrengths::filters` gives a unit, for each luma variance level and for chroma, with their kernel selection.
#[derive(Clone, Copy, Debug)]
pub struct CdefUnitFilters {
    luma: [CdefFilterPlan; 14],
    chroma: CdefFilterPlan,
    dirs: [[usize; 8]; 2],
    luma_active: bool,
    directions: bool,
    luma_bytes: bool,
}

impl CdefUnitFilters {
    /// The filters of a unit with `strengths`.
    pub fn new(strengths: &CdefStrengths) -> Self {
        let level_var = |level: usize| if level == 0 { 0 } else { 64 << (level - 1) };
        let luma = core::array::from_fn(|level| {
            CdefFilterPlan::new(strengths.filters(0, level_var(level))[0])
        });
        let dirs =
            [0, 1].map(|plane| core::array::from_fn(|dir| strengths.filters(dir, 64)[plane].dir));
        let pri_base = strengths.y_pri << strengths.coeff_shift;
        Self {
            luma,
            chroma: CdefFilterPlan::new(strengths.filters(0, 0)[1]),
            dirs,
            luma_active: strengths.y_sec != 0 || pri_base != 0,
            directions: pri_base != 0 || strengths.uv_pri != 0,
            luma_bytes: strengths.coeff_shift == 0 && luma.iter().all(|plan| plan.wide8),
        }
    }

    /// Whether every luma filter of the unit, over every variance, fits the 32-lane kernel of 8-bit samples, so that a segment gathered with `CdefLumaSegment::gather_bytes_with` filters.
    pub fn luma_bytes_suffice(&self) -> bool {
        self.luma_bytes
    }

    #[expect(clippy::inline_always, reason = "measured CDEF per-block hot path")]
    #[inline(always)]
    fn block(&self, y_dir: usize, var: i32) -> [CdefFilterPlan; 2] {
        let level = if var == 0 {
            0
        } else {
            1 + (var >> 6).checked_ilog2().unwrap_or(0).min(12) as usize
        };
        let (mut luma, mut chroma) = (self.luma[level.min(13)], self.chroma);
        luma.filter.dir = self.dirs[0][y_dir & 7];
        chroma.filter.dir = self.dirs[1][y_dir & 7];
        [luma, chroma]
    }
}

/// Which planes § 7.18.1 filters in one block of a segment: `luma` unless the block is luma-lossless, `chroma` unless both chroma planes are lossless.
#[derive(Clone, Copy, Debug, Default)]
pub struct CdefSegmentBlock {
    /// Whether the luma block is filtered.
    pub luma: bool,
    /// Whether the chroma pair is filtered.
    pub chroma: bool,
}

/// One segment's output rows: luma rows from the segment's first sample on with their stride, and, when its chroma pair was gathered, the pair segment and the U and V rows.
pub type CdefSegmentOutput<'a, T> = (
    (&'a mut [T], usize),
    Option<(&'a CdefPairSegment, [(&'a mut [T], usize); 2])>,
);

#[cfg(test)]
pub(crate) fn cdef_filter_segment<T: crate::ReconSample>(
    segment: &CdefLumaSegment,
    unit: &CdefUnitFilters,
    blocks: [CdefSegmentBlock; CDEF_SEGMENT_BLOCKS],
    fill_flat: [bool; 3],
    output: CdefSegmentOutput<'_, T>,
) -> bool {
    cdef_filter_segment_with(
        crate::test_backend(),
        segment,
        unit,
        blocks,
        fill_flat,
        output,
    )
}

/// Variant of `cdef_filter_segment_with` using the caller's startup-selected SIMD backend `backend`.
#[inline(never)]
pub fn cdef_filter_segment_with<T: crate::ReconSample>(
    backend: SimdBackend,
    segment: &CdefLumaSegment,
    unit: &CdefUnitFilters,
    blocks: [CdefSegmentBlock; CDEF_SEGMENT_BLOCKS],
    fill_flat: [bool; 3],
    output: CdefSegmentOutput<'_, T>,
) -> bool {
    let bytes = !segment.has_pad
        && size_of::<T>() == 1
        && output
            .1
            .as_ref()
            .is_none_or(|(pair, _)| pair.bytes_only && pair.has_bytes);
    if bytes {
        segment_backend::<T, true>(backend, segment, unit, blocks, fill_flat, output)
    } else {
        segment_backend::<T, false>(backend, segment, unit, blocks, fill_flat, output)
    }
}

/// [`segment_with`] on `backend`; `BYTES` compiles the loop for a bytes-only
/// 8-bit segment without the padded `u16` paths.
#[inline(never)]
fn segment_backend<T: crate::ReconSample, const BYTES: bool>(
    backend: SimdBackend,
    segment: &CdefLumaSegment,
    unit: &CdefUnitFilters,
    blocks: [CdefSegmentBlock; CDEF_SEGMENT_BLOCKS],
    fill_flat: [bool; 3],
    output: CdefSegmentOutput<'_, T>,
) -> bool {
    #[cfg(target_arch = "x86_64")]
    if let Some(avx2) = backend.avx2_token() {
        return splot_core::in_scope!(
            avx2,
            segment_with::<_, _, _, BYTES>(avx2, InLane, segment, unit, blocks, fill_flat, output)
        );
    }
    splot_core::with_simd!(backend, simd => segment_with::<_, _, _, BYTES>(
        simd, Ordered, segment, unit, blocks, fill_flat, output,
    ))
}

#[inline(always)]
fn segment_with<S: SimdToken, Q: QuadLanes<S>, T: crate::ReconSample, const BYTES: bool>(
    simd: S,
    quads: Q,
    segment: &CdefLumaSegment,
    unit: &CdefUnitFilters,
    blocks: [CdefSegmentBlock; CDEF_SEGMENT_BLOCKS],
    fill_flat: [bool; 3],
    ((luma_out, luma_stride), mut chroma): CdefSegmentOutput<'_, T>,
) -> bool {
    const WIDTH: usize = 8 * CDEF_SEGMENT_BLOCKS;
    let fits = |len: usize, stride: usize, rows: usize, width: usize| {
        stride >= width
            && stride
                .checked_mul(rows - 1)
                .and_then(|span| span.checked_add(width))
                .is_some_and(|span| span <= len)
    };
    if !fits(luma_out.len(), luma_stride, 8, WIDTH)
        || chroma.as_ref().is_some_and(|(_, planes)| {
            planes
                .iter()
                .any(|(rows, stride)| !fits(rows.len(), *stride, 4, WIDTH / 2))
        })
    {
        return false;
    }
    let shift = unit.luma[0].filter.coeff_shift;
    for (block, filters) in blocks.into_iter().enumerate() {
        let chroma_block = chroma.as_mut().filter(|_| filters.chroma);
        if !filters.luma && chroma_block.is_none() {
            continue;
        }
        let Some([least, greatest]) = segment.range(block) else {
            return false;
        };
        let packed = segment.padded_block_bytes(block);
        let luma = match (BYTES, segment.scratch(block)) {
            (true, _) => None,
            (false, Some(luma)) => Some(luma),
            (false, None) => return false,
        };
        let padded = !BYTES && segment.has_pad;
        let use_range = filters.luma && unit.luma_active;
        let luma_flat = use_range && least == greatest;
        let (y_dir, var) = if !unit.directions || luma_flat {
            (0, 0)
        } else if padded {
            let Some(luma) = luma else {
                return false;
            };
            quads.direction(
                simd,
                cdef_direction_input::<_, CDEF_SEGMENT_STRIDE, _>(simd, luma, shift),
            )
        } else if let Some(bytes) = packed {
            quads.direction(simd, direction_byte_rows(simd, bytes))
        } else {
            return false;
        };
        let [y_plan, uv_plan] = unit.block(y_dir, var);
        if filters.luma && (y_plan.filter.pri_str != 0 || y_plan.filter.sec_str != 0) {
            let Some(out) = luma_out.get_mut(8 * block..) else {
                return false;
            };
            let written = if luma_flat {
                !fill_flat[0] || fill_rows(out, luma_stride, 8, least).is_some()
            } else if let (true, Some(luma)) = (padded, luma) {
                luma_segment_with(
                    simd,
                    quads,
                    (luma, segment.block_bytes(block)),
                    Some([least, greatest]),
                    &y_plan,
                    (out, luma_stride),
                )
            } else {
                let range = i32::from(greatest) - i32::from(least);
                luma_wide8_with(simd, quads, packed, range, &y_plan, (out, luma_stride))
            };
            if !written {
                return false;
            }
        }
        let Some((pair, planes)) = chroma_block else {
            continue;
        };
        if uv_plan.filter.pri_str == 0 && uv_plan.filter.sec_str == 0 {
            continue;
        }
        let Some(range) = pair.range(block) else {
            return false;
        };
        let [(u, u_stride), (v, v_stride)] = planes;
        let (Some(u), Some(v)) = (u.get_mut(4 * block..), v.get_mut(4 * block..)) else {
            return false;
        };
        let written = if let Some(bytes) = pair.padded_block_bytes(block) {
            filter_byte_pair(
                simd,
                quads,
                bytes,
                range,
                &uv_plan,
                fill_flat,
                [(u, *u_stride), (v, *v_stride)],
            )
        } else {
            let (false, Some(pad)) = (BYTES, pair.block(block)) else {
                return false;
            };
            if range == 0 {
                (!fill_flat[1] || fill_rows(u, *u_stride, 4, pad[0]).is_some())
                    && (!fill_flat[2] || fill_rows(v, *v_stride, 4, pad[1]).is_some())
            } else {
                let mut output = [0u16; CDEF_PAIR_OUTPUT];
                pair_segment_with(
                    simd,
                    quads,
                    (pad, pair.block_bytes(block)),
                    range,
                    &uv_plan,
                    &mut output,
                ) && publish_pair(simd, &output, [(u, *u_stride), (v, *v_stride)]).is_some()
            }
        };
        if !written {
            return false;
        }
    }
    true
}

#[expect(clippy::inline_always, reason = "measured CDEF hot path")]
#[inline(always)]
fn fill_rows<T: crate::ReconSample>(
    rows: &mut [T],
    stride: usize,
    side: usize,
    value: u16,
) -> Option<()> {
    let value = T::try_from_u16(value).ok()?;
    for row in 0..side {
        rows.get_mut(row * stride..)?.get_mut(..side)?.fill(value);
    }
    Some(())
}

/// Writes the interleaved chroma pair `output` of `cdef_filter_block_chroma_pair` into the four rows of the U and V `planes` using the caller's startup-selected SIMD backend `backend`; `false` when a plane cannot hold them.
pub fn cdef_publish_chroma_pair_with<T: crate::ReconSample>(
    backend: SimdBackend,
    output: &[u16; CDEF_PAIR_OUTPUT],
    planes: [(&mut [T], usize); 2],
) -> bool {
    splot_core::with_simd!(backend, simd => publish_pair(simd, output, planes)).is_some()
}

#[expect(clippy::inline_always, reason = "measured CDEF hot path")]
#[inline(always)]
fn publish_pair<S: SimdToken, T: crate::ReconSample>(
    simd: S,
    output: &[u16; CDEF_PAIR_OUTPUT],
    planes: [(&mut [T], usize); 2],
) -> Option<()> {
    let row = |row: usize| u16x8::from_slice(simd, &output[8 * row..8 * row + 8]);
    let (low, high) = (
        simd.combine_u16x8(row(0), row(1)),
        simd.combine_u16x8(row(2), row(3)),
    );
    let [u, v] = planes;
    store_lanes(simd, simd.unzip_low_u16x16(low, high), u)?;
    store_lanes(simd, simd.unzip_high_u16x16(low, high), v)
}

#[expect(clippy::inline_always, reason = "measured CDEF hot path")]
#[inline(always)]
fn store_lanes<S: SimdToken, T: crate::ReconSample>(
    simd: S,
    lanes: u16x16<S>,
    (out, stride): (&mut [T], usize),
) -> Option<()> {
    if let Some(out) = T::u8_slice_mut(out) {
        let (low, high) = simd.split_u16x16(lanes);
        return store_quad(
            simd.saturating_narrow_u16x8(low, high).to_array(),
            out,
            stride,
            [0, 1, 2, 3],
        );
    }
    store_quad(
        lanes.to_array(),
        T::u16_slice_mut(out)?,
        stride,
        [0, 1, 2, 3],
    )
}

#[expect(clippy::inline_always, reason = "measured CDEF hot path")]
#[inline(always)]
fn store_quad<E: Copy>(
    lanes: [E; 16],
    out: &mut [E],
    stride: usize,
    order: [usize; 4],
) -> Option<()> {
    if !(4..=(1 << 24)).contains(&stride) {
        return None;
    }
    let rows = out.get_mut(..stride * 3 + 4)?;
    for (row, lanes) in order.into_iter().zip(lanes.chunks_exact(4)) {
        let start = row * stride;
        rows.get_mut(start..start + 4)?.copy_from_slice(lanes); // splot-copy-ok: publish the pair's deinterleaved samples
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(len: usize, seed: u32, value: impl Fn(u32) -> u16) -> Vec<u16> {
        let mut s = seed;
        (0..len)
            .map(|_| {
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                value(s)
            })
            .collect()
    }

    fn window_bounds(w: impl Iterator<Item = u16>) -> [u16; 2] {
        w.fold([u16::MAX, 0], |[lo, hi], s| [lo.min(s), hi.max(s)])
    }

    fn reference_block(
        plane: &[u16],
        stride: usize,
        (x, y): (usize, usize),
        (w, h): (usize, usize),
        filter: &CdefBlockFilter,
    ) -> Vec<u16> {
        let at = |x: isize, y: isize| CdefTap {
            value: i32::from(plane[y as usize * stride + x as usize]),
            available: true,
        };
        let mut out = Vec::with_capacity(w * h);
        for i in 0..h {
            for j in 0..w {
                let (px, py) = ((x + j) as isize, (y + i) as isize);
                let fetch = |dir: usize, k: usize, sign: isize| {
                    let [dy, dx] = CDEF_DIRECTIONS[dir & 7][k];
                    at(px + sign * dx as isize, py + sign * dy as isize)
                };
                let mut taps = CdefSampleTaps {
                    center: at(px, py).value,
                    primary: [[at(px, py); 2]; 2],
                    secondary: [[[at(px, py); 2]; 2]; 2],
                };
                for k in 0..2 {
                    for (si, sign) in [-1isize, 1].into_iter().enumerate() {
                        taps.primary[k][si] = fetch(filter.dir, k, sign);
                        for (di, off) in [6usize, 2].into_iter().enumerate() {
                            taps.secondary[k][si][di] = fetch(filter.dir + off, k, sign);
                        }
                    }
                }
                out.push(cdef_filter_sample(
                    &taps,
                    filter.pri_str,
                    filter.sec_str,
                    filter.damping,
                    filter.coeff_shift,
                ) as u16);
            }
        }
        out
    }

    #[test]
    fn gather_bounds_and_rejections() {
        let (width, stride) = (44, 48);
        let samples = noise(stride * 14, 0x2468_ace1, |s| (s >> 22) as u16);
        let mut luma = CdefLumaSegment::default();
        assert!(luma.gather(&samples, width, stride, (4, 3)));
        for block in 0..CDEF_SEGMENT_BLOCKS {
            let win = (1..13).flat_map(|y| {
                let s = y * stride + 2 + 8 * block;
                samples[s..s + 12].iter().copied()
            });
            assert_eq!(luma.range(block), Some(window_bounds(win)));
        }
        let u = noise(24 * 10, 0x1357_9bdf, |s| 300 + ((s >> 13) % 40) as u16);
        let v: Vec<u16> = (0..24 * 10)
            .map(|i| 300 + ((i % 24) * (i % 24)) as u16)
            .collect();
        let mut pair = CdefPairSegment::default();
        assert!(pair.gather(&u, &v, 24, 24, (3, 3)));
        for block in 0..CDEF_SEGMENT_BLOCKS {
            let pr = |p: &[u16]| {
                let [lo, hi] = window_bounds((1..9).flat_map(|y| {
                    let s = y * 24 + 1 + 4 * block;
                    p[s..s + 8].iter().copied()
                }));
                hi - lo
            };
            assert_eq!(pair.range(block), Some(pr(&u).max(pr(&v))));
        }
        for (lw, origin, len) in [
            (width, (1, 3), samples.len()),
            (width, (4, 1), samples.len()),
            (width, (11, 3), samples.len()),
            (width, (4, 3), 405),
            (usize::MAX, (usize::MAX, 3), samples.len()),
        ] {
            assert!(!luma.gather(&samples[..len], lw, stride, origin));
            assert_eq!(luma.range(3), Some([0, u16::MAX]));
            assert!(!pair.gather(&samples, &samples[..len], 24, stride, origin));
            assert_eq!(pair.range(3), Some(u16::MAX));
        }
        assert!(!luma.gather(&samples, width, width - 1, (4, 3)));
        assert!(!pair.gather(&samples, &samples, 24, 23, (3, 3)));
        let f = CdefBlockFilter {
            pri_str: 4,
            sec_str: 2,
            damping: 6,
            dir: 1,
            coeff_shift: 2,
        };
        let (mut out, mut pout) = ([0u16; 64], [0u16; CDEF_PAIR_OUTPUT]);
        for block in [CDEF_SEGMENT_BLOCKS, usize::MAX] {
            assert!(!cdef_filter_block_segment(
                &luma, block, &f, true, &mut out, 8
            ));
            assert!(!cdef_filter_block_chroma_pair_segment(
                &pair, block, &f, &mut pout
            ));
        }
        let mut short = [u16::MAX; 63];
        assert!(!cdef_filter_block_segment(
            &luma, 0, &f, true, &mut short, 8
        ));
        assert!(short.iter().all(|&x| x == u16::MAX));
    }

    type SegmentOutput<T> = ([T; 40 * 8], [T; 20 * 4], [T; 20 * 4]);

    #[test]
    #[ignore = "isolated kernel timing"]
    fn kernel_timing_cdef_pair() {
        time_cdef_pair::<u8>(8);
        time_cdef_pair::<u16>(10);
    }

    fn time_cdef_pair<T: crate::ReconSample>(depth: u8) {
        use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};

        const STRIDE: usize = 7;
        let (policy, resolved) = crate::kernel_backend::policy_and_backend();
        let backend = resolved.backend();
        let isa = backend.kind().as_str();
        let shift = u32::from(depth - 8);
        let [u, v] = [31, 71].map(|seed| noise(64, seed, |s| (s >> (32 - depth)) as u16));
        let pad: [u16; CDEF_PADDED_AREA] = core::array::from_fn(|i| {
            [u.as_slice(), v.as_slice()][i % 2]
                .get(i / 2)
                .copied()
                .unwrap_or(0)
        });
        let filter = CdefBlockFilter {
            pri_str: 6 << shift,
            sec_str: 2 << shift,
            damping: 4 + shift as i32,
            dir: 3,
            coeff_shift: shift,
        };
        let [u, v] = [u, v].map(|p| reference_block(&p, 8, (2, 2), (4, 4), &filter));
        let interleaved: [u16; CDEF_PAIR_OUTPUT] = core::array::from_fn(|i| [&u, &v][i % 2][i / 2]);
        let fixture = Fixture {
            workload_id: "",
            descriptor: "",
            input_fingerprint: 0,
            requested_policy: policy.as_str(),
            resolved_backend: resolved.name(),
            implementation: "",
            source: KernelSource::generic(isa),
            production_dispatch: false,
        };
        let label = format!("recon/cdef_chroma_pair/4x4/{depth}bit");
        let desc = format!(
            r#"{{"version":1,"parity":true,"bit_depth":{depth},"storage_bits":16,"width":4,"height":4,"source_stride":16,"primary":6,"secondary":2,"direction":3,"damping":{},"pixels_per_call":32}}"#,
            filter.damping,
        );
        splot_core::with_simd!(backend, simd => checked_case(
            &label,
            &Fixture {
                workload_id: &label, descriptor: &desc,
                input_fingerprint: fingerprint(pad.iter().flat_map(|&s| s.to_le_bytes())),
                implementation: &format!("cdef.chroma-pair.{isa}"), ..fixture
            },
            &mut [u16::MAX; CDEF_PAIR_OUTPUT],
            |out| cdef_filter_block_chroma_pair_rows(simd, &pad, 4, &filter, out),
            |out, wrote| { assert!(wrote); assert_eq!(*out, interleaved); },
        ));
        let label = format!("recon/cdef_publish_pair/4x4/{depth}bit");
        let desc = format!(
            r#"{{"version":1,"parity":true,"bit_depth":{depth},"storage_bits":{},"width":4,"height":4,"source_stride":8,"output_stride":{STRIDE},"guard":7,"pixels_per_call":32}}"#,
            8 * size_of::<T>(),
        );
        let guard = T::try_from_u16(7).unwrap();
        splot_core::with_simd!(backend, simd => checked_case(
            &label,
            &Fixture {
                workload_id: &label, descriptor: &desc,
                input_fingerprint: fingerprint(interleaved.iter().flat_map(|&s| s.to_le_bytes())),
                implementation: &format!("cdef.publish-pair.{isa}"), ..fixture
            },
            &mut [[guard; STRIDE * 4]; 2],
            |[u, v]| publish_pair(simd, &interleaved, [(u, STRIDE), (v, STRIDE)]),
            |out, wrote| {
                assert_eq!(wrote, Some(()));
                for (plane, want) in out.iter().zip([u.as_slice(), v.as_slice()]) {
                    for (i, &got) in plane.iter().enumerate() {
                        let (r, c) = (i / STRIDE, i % STRIDE);
                        assert_eq!(got.to_u16(), if c < 4 { want[r * 4 + c] } else { 7 });
                    }
                }
            },
        ));
    }

    #[test]
    #[ignore = "isolated kernel timing"]
    fn kernel_timing_cdef_segment() {
        let (policy, resolved) = crate::kernel_backend::policy_and_backend();
        time_cdef_segment::<u8, true>(policy, resolved, 8, 255);
        time_cdef_segment::<u8, false>(policy, resolved, 8, 255);
        for spread in [127, 255, 1023] {
            time_cdef_segment::<u16, false>(policy, resolved, 10, spread);
        }
    }

    fn time_cdef_segment<T: crate::ReconSample, const PACKED: bool>(
        policy: splot_core::simd::SimdPolicy,
        resolved: splot_core::simd::ResolvedBackend,
        depth: u8,
        spread: u16,
    ) {
        use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};

        let backend = resolved.backend();
        let base = ((1u16 << depth) - 1 - spread) / 2;
        let source = |seed| {
            noise(48 * 14, seed, |s| {
                base + (s % (u32::from(spread) + 1)) as u16
            })
        };
        let words = [source(0x1234), source(0x5678), source(0x9abc)];
        let [y, u, v] = words.each_ref().map(|p| {
            p.iter()
                .map(|&s| T::try_from_u16(s).unwrap())
                .collect::<Vec<_>>()
        });
        let mut segment = CdefLumaSegment::default();
        let mut pair = CdefPairSegment::default();
        if PACKED {
            assert!(segment.gather_bytes_with(backend, T::u8_slice(&y).unwrap(), 44, 48, (4, 3)));
            assert!(pair.gather_bytes_with(
                backend,
                T::u8_slice(&u).unwrap(),
                T::u8_slice(&v).unwrap(),
                22,
                24,
                (3, 3)
            ));
        } else {
            assert!(segment.gather_with(backend, &y, 44, 48, (4, 3)));
            assert!(pair.gather_with(backend, &u, &v, 22, 24, (3, 3)));
        }
        let strengths = CdefStrengths {
            y_pri: 6,
            y_sec: 2,
            uv_pri: 3,
            uv_sec: 1,
            damping: 4,
            coeff_shift: u32::from(depth - 8),
            uv_dir: CDEF_UV_DIR[1][1],
        };
        let unit = CdefUnitFilters::new(&strengths);
        assert!(!PACKED || unit.luma_bytes_suffice() && unit.chroma_bytes_suffice());
        let packing = if PACKED { "packed" } else { "padded" };
        let hash = fingerprint(words.iter().flatten().flat_map(|&s| s.to_le_bytes()));
        time_cdef_gather::<T, PACKED>(policy, resolved, [&y, &u, &v], depth, spread, hash);
        for (mask, active) in [
            ("all", [[true, true]; CDEF_SEGMENT_BLOCKS]),
            (
                "mixed",
                [[true, false], [false, true], [false, false], [true, true]],
            ),
        ] {
            let blocks = active.map(|[luma, chroma]| CdefSegmentBlock { luma, chroma });
            let workload = format!("recon/cdef-segment/{depth}bit/{packing}/spread{spread}/{mask}");
            let descriptor = format!(
                r#"{{"version":1,"parity":true,"bit_depth":{depth},"storage_bits":{},"luma_shape":[32,8],"chroma_shape":[16,4],"luma_stride":48,"chroma_stride":24,"luma_origin":[4,3],"chroma_origin":[3,3],"output_strides":[40,20,20],"guard":7,"spread":{spread},"strengths":[6,2,3,1,4],"prepared":"{packing}","active":{active:?}}}"#,
                8 * size_of::<T>(),
            );
            let guard = T::try_from_u16(7).unwrap();
            macro_rules! register {
                ($simd:ident, $quads:expr, $name:literal, $isa:expr, $source:expr) => {{
                    let mut out: SegmentOutput<T> = ([guard; 320], [guard; 80], [guard; 80]);
                    checked_case(
                        &format!("{workload}/{}", $name),
                        &Fixture {
                            workload_id: &workload,
                            descriptor: &descriptor,
                            input_fingerprint: hash,
                            requested_policy: policy.as_str(),
                            resolved_backend: resolved.name(),
                            implementation: &format!("cdef.segment.{}.{packing}.{}", $name, $isa),
                            source: $source,
                            production_dispatch: false,
                        },
                        &mut out,
                        |(y, u, v)| {
                            segment_with::<_, _, _, PACKED>(
                                $simd,
                                $quads,
                                &segment,
                                &unit,
                                blocks,
                                [true; 3],
                                ((y, 40), Some((&pair, [(u, 20), (v, 20)]))),
                            )
                        },
                        |(y, u, v), wrote| {
                            assert!(wrote);
                            let (ey, eu, ev) = reference_segment(
                                words.each_ref().map(Vec::as_slice),
                                &strengths,
                                blocks,
                            );
                            assert!(y.iter().map(|&s| s.to_u16()).eq(ey));
                            assert!(u.iter().map(|&s| s.to_u16()).eq(eu));
                            assert!(v.iter().map(|&s| s.to_u16()).eq(ev));
                        },
                    );
                }};
            }
            let isa = backend.kind().as_str();
            splot_core::with_simd!(backend, simd => register!(simd, Ordered, "generic", isa, KernelSource::generic(isa)));
            #[cfg(target_arch = "x86_64")]
            if let Some(token) = backend.avx2_token() {
                splot_core::in_scope!(
                    token,
                    register!(
                        token,
                        InLane,
                        "native",
                        "avx2",
                        KernelSource::NativeSimd("avx2")
                    )
                );
            }
        }
    }

    fn time_cdef_gather<T: crate::ReconSample, const PACKED: bool>(
        policy: splot_core::simd::SimdPolicy,
        resolved: splot_core::simd::ResolvedBackend,
        [y, u, v]: [&[T]; 3],
        depth: u8,
        spread: u16,
        hash: u64,
    ) {
        use crate::kernel_timing::{Fixture, KernelSource, checked_case};

        let backend = resolved.backend();
        let isa = backend.kind().as_str();
        let packing = if PACKED { "packed" } else { "padded" };
        let expected_y: [u16; LUMA_SEGMENT_AREA] = core::array::from_fn(|i| {
            if i < 36 * 12 {
                y[(i / 36 + 1) * 48 + 2 + i % 36].to_u16()
            } else {
                0
            }
        });
        let expected_uv: [u16; PAIR_SEGMENT_AREA] = core::array::from_fn(|i| {
            if i < 40 * 8 {
                [u, v][i % 2][(i / 40 + 1) * 24 + 1 + (i % 40) / 2].to_u16()
            } else {
                0
            }
        });
        let bounds_y: [[u16; 2]; CDEF_SEGMENT_BLOCKS] = core::array::from_fn(|b| {
            window_bounds(
                expected_y[..36 * 12]
                    .chunks_exact(36)
                    .flat_map(|row| row[b * 8..b * 8 + 12].iter().copied()),
            )
        });
        let bounds_uv: [u16; CDEF_SEGMENT_BLOCKS] = core::array::from_fn(|b| {
            let range = |plane| {
                let [lo, hi] = window_bounds(
                    expected_uv[..40 * 8]
                        .chunks_exact(40)
                        .flat_map(|row| row[b * 8 + plane..b * 8 + 16].iter().step_by(2).copied()),
                );
                hi - lo
            };
            range(0).max(range(1))
        });
        macro_rules! register {
            ($simd:ident, $bounds:expr, $name:literal, $isa:expr, $source:expr) => {{
                macro_rules! measure {
                    ($plane:literal, $state:expr, $run:expr, $check:expr) => {{
                        let workload = format!("recon/cdef-gather/{depth}bit/{packing}/spread{spread}/{}", $plane);
                        let descriptor = format!(
                            r#"{{"version":1,"parity":true,"bit_depth":{depth},"storage_bits":{},"luma_stride":48,"chroma_stride":24,"luma_origin":[4,3],"chroma_origin":[3,3],"luma_window":[36,12],"chroma_window":[20,8],"spread":{spread},"prepared":"{packing}","planes":"{}"}}"#,
                            8 * size_of::<T>(), $plane
                        );
                        checked_case(
                            &format!("{workload}/{}", $name),
                            &Fixture {
                                workload_id: &workload, descriptor: &descriptor, input_fingerprint: hash,
                                requested_policy: policy.as_str(), resolved_backend: resolved.name(),
                                implementation: &format!("cdef.gather.{}.{}.{}", $plane, $name, $isa),
                                source: $source, production_dispatch: false,
                            },
                            $state, $run, $check,
                        );
                    }};
                }
                measure!("luma", &mut CdefLumaSegment::default(), |out| {
                    if PACKED {
                        gather_luma_bytes_with($simd, $bounds, T::u8_slice(y).unwrap(), 44, 48, &mut out.bytes, (4, 3))
                    } else {
                        gather_luma_with($simd, $bounds, y, 44, 48, (&mut out.pad, &mut out.bytes), (4, 3))
                    }
                }, |out, bounds| {
                    assert_eq!(bounds, Some(bounds_y));
                    if PACKED {
                        for (b, window) in out.bytes.chunks_exact(LUMA_BYTE_BLOCK).take(4).enumerate() {
                            for (i, &got) in window.iter().enumerate() {
                                let x = if b == 3 && i % 16 >= 12 { 20 + i % 4 } else { b * 8 + i % 16 };
                                assert_eq!(got ^ 0x80, expected_y[36 * (i / 16) + x] as u8);
                            }
                        }
                    } else {
                        assert_eq!(out.pad, expected_y);
                        if depth == 8 {
                            assert!(out.bytes[..36 * 12].iter().zip(expected_y).all(|(&a, b)| a ^ 0x80 == b as u8));
                        }
                    }
                });
                measure!("pair", &mut CdefPairSegment::default(), |out| {
                    gather_pair_with::<_, _, T, PACKED>($simd, $bounds, u, v, 22, 24, (&mut out.pad, &mut out.bytes), (3, 3))
                }, |out, bounds| {
                    assert_eq!(bounds, Some(bounds_uv));
                    if PACKED {
                        for (b, window) in out.bytes.chunks_exact(PAIR_BYTE_BLOCK).take(4).enumerate() {
                            for (i, &got) in window.iter().enumerate() {
                                assert_eq!(got ^ 0x80, expected_uv[40 * (i / 16) + 8 * b + i % 16] as u8);
                            }
                        }
                    } else {
                        assert_eq!(out.pad, expected_uv);
                        if depth == 8 {
                            assert!(out.bytes[..40 * 8].iter().zip(expected_uv).all(|(&a, b)| a ^ 0x80 == b as u8));
                        }
                    }
                });
            }};
        }
        splot_core::with_simd!(backend, simd => register!(simd, Reduced, "generic", isa, KernelSource::generic(isa)));
        #[cfg(target_arch = "x86_64")]
        if let Some(token) = backend.avx2_token() {
            splot_core::in_scope!(
                token,
                register!(
                    token,
                    MinPos,
                    "native",
                    "avx2",
                    KernelSource::NativeSimd("avx2")
                )
            );
        }
    }

    fn reference_segment(
        [luma, u, v]: [&[u16]; 3],
        st: &CdefStrengths,
        blocks: [CdefSegmentBlock; CDEF_SEGMENT_BLOCKS],
    ) -> SegmentOutput<u16> {
        let stride = 48;
        let mut want = ([7u16; 40 * 8], [7u16; 20 * 4], [7u16; 20 * 4]);
        for (b, fl) in blocks.into_iter().enumerate() {
            let inp = core::array::from_fn(|i| {
                core::array::from_fn(|j| {
                    i32::from(luma[(3 + i) * stride + 4 + 8 * b + j] >> st.coeff_shift) - 128
                })
            });
            let (yd, var) = if st.y_pri == 0 && st.uv_pri == 0 {
                (0, 0)
            } else {
                cdef_direction(&inp)
            };
            let [yf, uvf] = st.filters(yd, var);
            let wr = |out: &mut [u16], os: usize, w: usize, s: Vec<u16>| {
                for (r, l) in s.chunks(w).enumerate() {
                    out[r * os..r * os + w].copy_from_slice(l); // splot-copy-ok: stage padded 8x8 test segment
                }
            };
            if fl.luma && (yf.pri_str != 0 || yf.sec_str != 0) {
                wr(
                    &mut want.0[8 * b..],
                    40,
                    8,
                    reference_block(luma, stride, (4 + 8 * b, 3), (8, 8), &yf),
                );
            }
            if fl.chroma && (st.uv_pri != 0 || st.uv_sec != 0) {
                for (p, o) in [(u, &mut want.1), (v, &mut want.2)] {
                    wr(
                        &mut o[4 * b..],
                        20,
                        4,
                        reference_block(p, 24, (3 + 4 * b, 3), (4, 4), &uvf),
                    );
                }
            }
        }
        want
    }

    #[test]
    fn segment_and_bytes_only_filter_match_per_sample_oracle() {
        let (width, stride) = (44, 48);
        let sets = [
            (4, 2, 3, 1, 4),
            (15, 4, 15, 4, 6),
            (0, 1, 7, 0, 5),
            (9, 2, 0, 1, 6),
        ];
        let patterns = [
            [(true, true); 4],
            [(true, false), (false, true), (false, false), (true, true)],
        ];
        for (seed, (shift, spread)) in [(0, 1), (0, 40), (0, 255), (2, 3), (2, 60), (2, 1023)]
            .into_iter()
            .enumerate()
        {
            let max = (256u32 << shift) - 1;
            let val = |s: u32| {
                let base = (max / 2).saturating_sub(spread / 2);
                (base + (s >> 8) % (spread + 1)).min(max) as u16
            };
            let mut luma = noise(stride * 14, 0x1234 + seed as u32, val);
            let flat = luma[stride + 26];
            for r in 1..13 {
                luma[r * stride + 26..r * stride + 38].fill(flat);
            }
            let u = noise(24 * 10, 0x5678 + seed as u32, val);
            let v = noise(24 * 10, 0x9abc + seed as u32, val);
            let (mut seg, mut pair) = (CdefLumaSegment::default(), CdefPairSegment::default());
            let to_u8 = |p: &[u16]| p.iter().map(|&s| s as u8).collect::<Vec<u8>>();
            let (l8, u8_, v8) = (to_u8(&luma), to_u8(&u), to_u8(&v));
            for (y_pri, y_sec, uv_pri, uv_sec, damping) in sets {
                let st = CdefStrengths {
                    y_pri,
                    y_sec,
                    uv_pri,
                    uv_sec,
                    damping,
                    coeff_shift: shift,
                    uv_dir: CDEF_UV_DIR[1][1],
                };
                let unit = CdefUnitFilters::new(&st);
                for pat in patterns {
                    let blocks = pat.map(|(luma, chroma)| CdefSegmentBlock { luma, chroma });
                    let want = reference_segment([&luma, &u, &v], &st, blocks);
                    let (mut o, mut ou, mut ov) = ([7u16; 40 * 8], [7u16; 20 * 4], [7u16; 20 * 4]);
                    assert!(seg.gather(&luma, width, stride, (4, 3)));
                    assert!(pair.gather(&u, &v, 22, 24, (3, 3)));
                    assert!(cdef_filter_segment(
                        &seg,
                        &unit,
                        blocks,
                        [true; 3],
                        ((&mut o, 40), Some((&pair, [(&mut ou, 20), (&mut ov, 20)])))
                    ));
                    assert_eq!((o, ou, ov), want);
                    if shift == 0 {
                        let (mut o8, mut u8o, mut v8o) =
                            ([7u8; 40 * 8], [7u8; 20 * 4], [7u8; 20 * 4]);
                        assert!(seg.gather_bytes_with(
                            crate::test_backend(),
                            &l8,
                            width,
                            stride,
                            (4, 3)
                        ));
                        assert!(pair.gather_bytes_with(
                            crate::test_backend(),
                            &u8_,
                            &v8,
                            22,
                            24,
                            (3, 3)
                        ));
                        assert!(cdef_filter_segment(
                            &seg,
                            &unit,
                            blocks,
                            [true; 3],
                            (
                                (&mut o8, 40),
                                Some((&pair, [(&mut u8o, 20), (&mut v8o, 20)]))
                            )
                        ));
                        assert!(o8.iter().map(|&b| u16::from(b)).eq(want.0));
                        assert!(u8o.iter().map(|&b| u16::from(b)).eq(want.1));
                        assert!(v8o.iter().map(|&b| u16::from(b)).eq(want.2));
                    }
                }
            }
        }
    }

    #[test]
    fn u8_quad_and_filter_plan_modes_match_oracle() {
        const STRIDE: usize = CDEF_SEGMENT_STRIDE;
        const SPAN: usize = 7 * STRIDE + 8;
        const AREA: usize = CDEF_SEGMENT_BLOCK_AREA;
        for (pri_str, sec_str, damping) in (-2..66)
            .step_by(6)
            .flat_map(|p| [0, 2, 4, 16, -1].map(|s| (p, s)))
            .flat_map(|(p, s)| [0, 3, 6, 9].map(|d| (p, s, d)))
        {
            let f = CdefBlockFilter {
                pri_str,
                sec_str,
                damping,
                dir: 0,
                coeff_shift: 0,
            };
            let plan = CdefFilterPlan::new(f);
            for r in [0, 1, 3, 8, 32, 127, 255, 1023, 65_535] {
                assert_eq!(plan.mode(r), cdef_window_mode(&f, r));
            }
        }
        for (seed, (shift, mode)) in [(0u32, 0u8), (2, 1), (2, 2), (0, 3)]
            .into_iter()
            .enumerate()
        {
            let luma: Vec<u16> = noise(48 * 14, 0x7f4a_7c15 ^ seed as u32, |s| (s >> 16) as u16)
                .into_iter()
                .enumerate()
                .map(|(i, s)| match mode {
                    0 => s & 255,
                    1 => 300 + (s & 255),
                    2 => 1023 - 127 * ((i % 48 + i / 48) & 1) as u16,
                    _ => 255 * ((i % 48 + i / 48) & 1) as u16,
                })
                .collect();
            let mut seg = CdefLumaSegment::default();
            assert!(seg.gather(&luma, 44, 48, (4, 3)));
            for (pri_str, sec_str, damping) in [(4, 2, 4), (21, 0, 5), (0, 10, 6), (12, 8, 5)] {
                let f = CdefBlockFilter {
                    pri_str,
                    sec_str,
                    damping,
                    dir: (pri_str + sec_str) as usize % 8,
                    coeff_shift: shift,
                };
                let plan = CdefFilterPlan::new(f);
                let pad = seg.block(0).unwrap();
                let [base, max] = seg.range(0).unwrap();
                let want = reference_block(&luma, 48, (4, 3), (8, 8), &f);
                let mut wide = [0u16; 64];
                fearless_simd::dispatch!(fearless_simd::Level::baseline(), simd => {
                    if max - base <= 127 {
                        let _ = cdef_by_families!(f, cdef_filter_rows_u8_quad::<_, _, _, STRIDE, 2, 8, SPAN, AREA, QUAD_SIGNED>(simd, Ordered, (pad, &plan, base, &CDEF_SEGMENT_TAP_STARTS), (&mut wide, 8)), Some(()));
                    } else {
                        let _ = cdef_by_families!(f, cdef_filter_rows_u8_quad::<_, _, _, STRIDE, 2, 8, SPAN, AREA, QUAD_REBASED>(simd, Ordered, (pad, &plan, base, &CDEF_SEGMENT_TAP_STARTS), (&mut wide, 8)), Some(()));
                    }
                });
                assert_eq!(wide[..], want[..]);
            }
        }
    }
}
