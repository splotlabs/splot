// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Row segments of [`CDEF_SEGMENT_BLOCKS`] interior CDEF blocks, gathered once
//! per plane, and the § 7.18.3 filters that read them.
//!
//! A segment's scratch and the sample range of each block's window are
//! private and only its gather writes them, so a range always bounds the
//! samples that it describes. The filters select their kernel from that
//! range.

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
/// The byte scratch of an 8-bit segment, past which an 8-byte row read may
/// load 16 bytes.
const LUMA_BLOCK_BYTES: usize = CDEF_SEGMENT_BLOCK_AREA + 8;
const PAIR_BLOCK_BYTES: usize = CDEF_PAIR_SEGMENT_BLOCK_AREA + 8;

/// The tap rows of one luma row segment of [`CDEF_SEGMENT_BLOCKS`] 8x8
/// blocks at [`CDEF_SEGMENT_STRIDE`] lanes per row, and the least and
/// greatest sample of each block's 12x12 window.
pub struct CdefLumaSegment {
    pad: [u16; LUMA_SEGMENT_AREA],
    /// Bytes offset by 128, row-major with `has_pad`, else 16-byte rows per block.
    bytes: [u8; LUMA_BYTES_AREA],
    has_bytes: bool,
    /// Whether `pad` holds the segment, which a bytes-only gather skips.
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

    /// Copies the tap rows of the segment whose first block starts at column
    /// `origin.0`, row `origin.1` of `samples` using `backend`.
    pub fn gather_with<T: crate::ReconSample>(
        &mut self,
        backend: SimdBackend,
        samples: &[T],
        width: usize,
        stride: usize,
        origin: (usize, usize),
    ) -> bool {
        let ranges = run_gather(
            backend,
            LumaPadGather {
                samples,
                width,
                stride,
                pad: &mut self.pad,
                bytes: &mut self.bytes,
                origin,
            },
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
        let ranges = run_gather(
            backend,
            LumaBytesGather {
                samples,
                width,
                stride,
                bytes: &mut self.bytes,
                origin,
            },
        );
        self.ranges = ranges.unwrap_or([[0, u16::MAX]; CDEF_SEGMENT_BLOCKS]);
        self.has_bytes = ranges.is_some();
        self.has_pad = false;
        ranges.is_some()
    }

    /// [`CdefLumaSegment::block`] as offset bytes, for an 8-bit segment.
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

    /// The scratch from the first tap-reach lane of block `block` on, or
    /// `None` when `block` is not below [`CDEF_SEGMENT_BLOCKS`].
    #[inline]
    pub fn block(&self, block: usize) -> Option<&[u16; CDEF_SEGMENT_BLOCK_AREA]> {
        if !self.has_pad {
            return None;
        }
        self.scratch(block)
    }

    /// The `u16` scratch of block `block`, whether or not it holds the
    /// segment.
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

/// The tap rows of one row segment of both chroma planes, interleaved as
/// for [`cdef_filter_block_chroma_pair_with`] at [`CDEF_PAIR_SEGMENT_STRIDE`]
/// lanes per row, and for each 4x4 block the larger of its two planes'
/// window ranges (greatest minus least sample).
pub struct CdefPairSegment {
    pad: [u16; PAIR_SEGMENT_AREA],
    /// The scratch of an 8-bit segment as bytes offset by 128, `has_bytes`.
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
        let ranges = run_gather(
            backend,
            PairGather::<T, PACKED> {
                u,
                v,
                width,
                stride,
                pad: &mut self.pad,
                bytes: &mut self.bytes,
                origin,
            },
        );
        self.ranges = ranges.unwrap_or([u16::MAX; CDEF_SEGMENT_BLOCKS]);
        self.has_bytes = ranges.is_some() && (PACKED || T::u8_slice(u).is_some());
        self.bytes_only = PACKED;
        ranges.is_some()
    }

    /// [`CdefPairSegment::block`] as offset bytes, for an 8-bit segment.
    #[inline]
    fn block_bytes(&self, block: usize) -> Option<&[u8; PAIR_BLOCK_BYTES]> {
        if self.bytes_only || !self.has_bytes || block >= CDEF_SEGMENT_BLOCKS {
            return None;
        }
        self.bytes.get(8 * block..)?.first_chunk()
    }

    /// [`CdefLumaSegment::block`] for the interleaved chroma pair. Bytes-only
    /// gathers do not hold this view.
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

/// The `rows` rows of `span` samples from column `x0 - TAP_REACH`, row
/// `y0 - TAP_REACH` on, as one slice whose row `r` starts at `r * stride`,
/// provided they lie inside `width` and `samples` and rows `stride` apart do
/// not overlap (`stride` is at least `width`).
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

/// How a gather reduces eight `u16` lanes to their least and greatest.
trait LaneBounds<S: SimdToken>: Copy {
    fn bounds(self, simd: S, min: u16x8<S>, max: u16x8<S>) -> [u16; 2];
}

/// The generic lane reductions.
#[derive(Clone, Copy)]
struct Reduced;

impl<S: SimdToken> LaneBounds<S> for Reduced {
    #[expect(clippy::inline_always, reason = "measured CDEF gather hot path")]
    #[inline(always)]
    fn bounds(self, _simd: S, min: u16x8<S>, max: u16x8<S>) -> [u16; 2] {
        [min.reduce_min(), max.reduce_max()]
    }
}

/// `phminposuw` reductions, the greatest lane as the complement of the
/// least complemented one.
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

/// The least and greatest lanes of `min` and `max` over lanes `0..8` and
/// lanes `0..4` of the next eighth `next_min`/`next_max`.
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

trait SegmentGather<O> {
    fn run<S: SimdToken, R: LaneBounds<S>>(self, simd: S, reduce: R) -> Option<O>;
}

#[inline]
fn run_gather<O>(backend: SimdBackend, op: impl SegmentGather<O>) -> Option<O> {
    #[cfg(target_arch = "x86_64")]
    if let Some(avx2) = backend.avx2_token() {
        return splot_core::in_scope!(avx2, op.run(avx2, MinPos));
    }
    splot_core::with_simd!(backend, simd => op.run(simd, Reduced))
}

struct LumaPadGather<'a, T> {
    samples: &'a [T],
    width: usize,
    stride: usize,
    pad: &'a mut [u16; LUMA_SEGMENT_AREA],
    bytes: &'a mut [u8; LUMA_BYTES_AREA],
    origin: (usize, usize),
}

impl<T: crate::ReconSample> SegmentGather<[[u16; 2]; CDEF_SEGMENT_BLOCKS]>
    for LumaPadGather<'_, T>
{
    #[inline]
    fn run<S: SimdToken, R: LaneBounds<S>>(
        self,
        simd: S,
        reduce: R,
    ) -> Option<[[u16; 2]; CDEF_SEGMENT_BLOCKS]> {
        gather_luma_with(
            simd,
            reduce,
            self.samples,
            self.width,
            self.stride,
            (self.pad, self.bytes),
            self.origin,
        )
    }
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

/// The 8-lane `u16` chunks at columns 0, 8, 16, 24 and
/// `CDEF_SEGMENT_STRIDE - 8` of a row whose bytes from 0 are `head` and
/// from 4 are `tail`.
#[expect(clippy::inline_always, reason = "measured CDEF gather hot path")]
#[inline(always)]
fn byte_eighths<S: SimdToken>(simd: S, head: u8x32<S>, tail: u8x32<S>) -> [u16x8<S>; 5] {
    let (first, second) = simd.widen_u8x32(head);
    let ((a, b), (c, d)) = (simd.split_u16x16(first), simd.split_u16x16(second));
    [a, b, c, d, simd.split_u16x16(simd.widen_u8x32(tail).1).1]
}

/// The least and greatest sample of each block's 12-column window from the
/// column-wise least and greatest of a segment's rows at the chunk starts
/// of [`byte_eighths`].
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

struct PairGather<'a, T, const PACKED: bool> {
    u: &'a [T],
    v: &'a [T],
    width: usize,
    stride: usize,
    pad: &'a mut [u16; PAIR_SEGMENT_AREA],
    bytes: &'a mut [u8; PAIR_BYTES_AREA],
    origin: (usize, usize),
}

impl<T: crate::ReconSample, const PACKED: bool> SegmentGather<[u16; CDEF_SEGMENT_BLOCKS]>
    for PairGather<'_, T, PACKED>
{
    #[inline]
    fn run<S: SimdToken, R: LaneBounds<S>>(
        self,
        simd: S,
        reduce: R,
    ) -> Option<[u16; CDEF_SEGMENT_BLOCKS]> {
        gather_pair_with::<_, _, _, PACKED>(
            simd,
            reduce,
            self.u,
            self.v,
            self.width,
            self.stride,
            (self.pad, self.bytes),
            self.origin,
        )
    }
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

/// The larger plane window range of each block from the column-wise least
/// and greatest of the two planes' rows at the chunk starts of
/// [`pair_eighths`].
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

/// The 8-column chunks of a chroma row from columns 0, 8 and
/// `PAIR_SPAN - 8` as `u16` lanes.
#[expect(clippy::inline_always, reason = "measured CDEF gather hot path")]
#[inline(always)]
fn pair_eighths<S: SimdToken>(simd: S, row: &[u16; PAIR_SPAN]) -> [u16x8<S>; 3] {
    let eighth = |start: usize| u16x8::from_slice(simd, &row[start..start + 8]);
    [eighth(0), eighth(8), eighth(PAIR_SPAN - 8)]
}

/// [`cdef_filter_block_chroma_pair_with`] for block `block` of `segment`. The
/// block's window range selects the kernel: the linear kernel, which skips
/// `constrain`, when `cdef_window_mode` calls the range linear; its `CLAMP`
/// mode, which clips each tap to the centre -/+ strength, when it calls it
/// clamped; else the 32-lane kernel when
/// `cdef_wide8_fits` admits the filter, or the general kernel. The taps of
/// one lane all come from one plane, so the larger plane range bounds every
/// tap difference. Returns `false` when `block` is not below
/// [`CDEF_SEGMENT_BLOCKS`].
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

/// Whether [`cdef_filter_rows_wide8`] computes `filter` exactly: besides
/// [`cdef_i8_diffs_fit`], the primary sum `2 * pair0 + pair1`, at most
/// `6 * pri_str`, and the secondary sum `2 * family0 + family1`, at most
/// `12 * sec_str`, fit `i8`.
#[inline]
fn cdef_wide8_fits(filter: &CdefBlockFilter) -> bool {
    cdef_i8_diffs_fit(filter) && filter.pri_str <= 21 && filter.sec_str <= 10
}

/// How [`cdef_filter_rows_wide8`] packs four 8-lane rows, two `i16` row
/// pairs, into one `i8` vector and back.
trait QuadLanes<S: SimdToken>: Copy {
    /// The block rows, from the first of four, that the lanes hold in
    /// order, eight each.
    const ROWS: [usize; 4];
    /// Whether one vector holds the four rows, so that
    /// [`cdef_filter_rows_u8_quad`] is the wider kernel.
    const QUAD: bool;
    /// The row pairs saturated to `i8`.
    fn narrow(self, simd: S, pairs: [i16x16<S>; 2]) -> i8x32<S>;
    /// The row pairs, every lane below 256, as `u8`.
    fn pack(self, simd: S, pairs: [u16x16<S>; 2]) -> u8x32<S>;
    /// The inverse of [`QuadLanes::narrow`] for lanes that fit `i8`.
    fn widen(self, simd: S, lanes: i8x32<S>) -> [i16x16<S>; 2];
    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn round_single(self, simd: S, taps: i8x32<S>, scale: i16) -> i8x32<S> {
        self.narrow(simd, {
            let [low, high] = self.widen(simd, taps);
            [cdef_round(low * scale), cdef_round(high * scale)]
        })
    }

    /// Extracts the first eight bytes from each padded 16-byte row.
    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn padded_rows(self, simd: S, a: u64x4<S>, b: u64x4<S>) -> i8x32<S> {
        simd.unzip_low_u64x4(a, b).bitcast()
    }
    /// The direction and variance of a block's already centered luma rows.
    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn direction(self, simd: S, rows: [i16x8<S>; 8]) -> (usize, i32) {
        cdef_direction_rows(simd, rows)
    }
    /// `diff`, whose absolute value is `magnitude`, clamped to `-clip..=clip`
    /// for a `clip` below 128.
    fn clamp(self, simd: S, diff: i8x32<S>, magnitude: u8x32<S>, clip: u8x32<S>) -> i8x32<S>;
}

/// Rows in order: the first pair fills lanes `0..16`.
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

/// Rows 0, 2, 1, 3, the order in which an in-lane AVX2 saturating pack of
/// the `i16` row pairs leaves them.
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
    /// The smaller of `magnitude` and `clip` with the sign of `diff`.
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

/// AV2 § 7.18.3 CDEF over interior 8x8 luma block `block` of `segment`.
/// With `use_range`, the block's window range selects the kernel: the
/// linear kernel, which skips `constrain`, when `cdef_window_mode` calls
/// the range linear; its `CLAMP` mode, which clips each tap to the centre -/+
/// strength, when it calls it clamped; else the 32-lane kernel
/// when `cdef_wide8_fits` admits the filter, or `u8` lanes when the range is
/// below 256 and the filter fits them. Other blocks take the
/// kernel of [`cdef_filter_block_interior_to`]. Returns `false` without
/// writing when `block` is not below [`CDEF_SEGMENT_BLOCKS`], `out_stride` is
/// below 8, or `out` cannot hold the block at `out_stride`.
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

/// A 64x64 unit's § 7.18.1 strengths and damping as signalled, `BitDepth -
/// 8`, and the `Cdef_Uv_Dir[SubsamplingX][SubsamplingY]` row.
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
    /// The § 7.18.1 luma and chroma filters of a block whose § 7.18.2
    /// direction is `y_dir` with variance `var`.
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

/// A filter and what selects its kernel: the `constrain` dampingAdj of each
/// strength and the largest window ranges that [`cdef_window_mode`] calls
/// linear and clamped.
#[derive(Clone, Copy, Debug)]
struct CdefFilterPlan {
    filter: CdefBlockFilter,
    adj: [i32; 2],
    linear_max: i32,
    clamped_max: i32,
    wide8: bool,
    u8_lanes: bool,
    i8_diffs: bool,
    /// [`QUAD_DIFFS`] computes the filter exactly.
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

    /// [`cdef_window_mode`] of the filter for a window spanning `range`.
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

/// The filters [`CdefStrengths::filters`] gives a unit, for each luma
/// variance level and for chroma, with their kernel selection.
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

    /// Whether every luma filter of the unit, over every variance, fits the
    /// 32-lane kernel of 8-bit samples, so that a segment gathered with
    /// [`CdefLumaSegment::gather_bytes_with`] filters.
    pub fn luma_bytes_suffice(&self) -> bool {
        self.luma_bytes
    }

    /// The luma and chroma filters of a block with § 7.18.2 direction
    /// `y_dir` and variance `var`.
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

/// Which planes § 7.18.1 filters in one block of a segment: `luma` unless
/// the block is luma-lossless, `chroma` unless both chroma planes are
/// lossless. A block with neither, or one whose 8x8 is all skipped, is left
/// as it is.
#[derive(Clone, Copy, Debug, Default)]
pub struct CdefSegmentBlock {
    /// Whether the luma block is filtered.
    pub luma: bool,
    /// Whether the chroma pair is filtered.
    pub chroma: bool,
}

/// One segment's output rows: luma rows from the segment's first sample on
/// with their stride, and, when its chroma pair was gathered, the pair
/// segment and the U and V rows.
pub type CdefSegmentOutput<'a, T> = (
    (&'a mut [T], usize),
    Option<(&'a CdefPairSegment, [(&'a mut [T], usize); 2])>,
);

/// AV2 § 7.18.2 and § 7.18.3 CDEF over the [`CDEF_SEGMENT_BLOCKS`] blocks of
/// a gathered segment with the unit's `strengths`. Each block takes the
/// direction and kernel of `cdef_filter_block_segment` and
/// `cdef_filter_block_chroma_pair_segment`; a block whose window is flat or
/// whose adjusted luma strength drops to zero filters to itself, and is
/// written only for the planes `fill_flat` marks (luma, U, V). Returns `false`
/// when the rows cannot hold the segment.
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

/// Variant of [`cdef_filter_segment_with`] using the caller's startup-selected
/// SIMD backend `backend`. Kept out of line: inlined into its one caller, the
/// block loop sits deep enough that LLVM rates the call of the direction
/// kernel, a `kernel!` body that can only be `#[inline]`, cold and leaves it
/// out of line, 20 instructions a block more.
#[inline(never)]
pub fn cdef_filter_segment_with<T: crate::ReconSample>(
    backend: SimdBackend,
    segment: &CdefLumaSegment,
    unit: &CdefUnitFilters,
    blocks: [CdefSegmentBlock; CDEF_SEGMENT_BLOCKS],
    fill_flat: [bool; 3],
    output: CdefSegmentOutput<'_, T>,
) -> bool {
    if !segment.has_pad
        && core::mem::size_of::<T>() == 1
        && output
            .1
            .as_ref()
            .is_none_or(|(pair, _)| pair.bytes_only && pair.has_bytes)
    {
        let ((luma_out, luma_stride), chroma) = output;
        let Some(luma_out) = T::u8_slice_mut(luma_out) else {
            return false;
        };
        let chroma = match chroma {
            None => None,
            Some((pair, [(u, u_stride), (v, v_stride)])) => {
                let (Some(u), Some(v)) = (T::u8_slice_mut(u), T::u8_slice_mut(v)) else {
                    return false;
                };
                Some((pair, [(u, u_stride), (v, v_stride)]))
            }
        };
        let output = ((luma_out, luma_stride), chroma);
        #[cfg(target_arch = "x86_64")]
        if let Some(avx2) = backend.avx2_token() {
            return splot_core::in_scope!(
                avx2,
                segment_bytes_u8(avx2, InLane, segment, unit, blocks, fill_flat, output)
            );
        }
        return cdef_filter_segment_bytes_u8_portable(
            backend, segment, unit, blocks, fill_flat, output,
        );
    }
    segment_pad_with(backend, segment, unit, blocks, fill_flat, output)
}

#[inline(never)]
fn segment_pad_with<T: crate::ReconSample>(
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
            segment_with(avx2, InLane, segment, unit, blocks, fill_flat, output)
        );
    }
    splot_core::with_simd!(backend, simd => segment_with(
        simd, Ordered, segment, unit, blocks, fill_flat, output,
    ))
}

#[inline]
fn segment_output_fits(
    luma_len: usize,
    luma_stride: usize,
    chroma: Option<[(usize, usize); 2]>,
) -> bool {
    const WIDTH: usize = 8 * CDEF_SEGMENT_BLOCKS;
    let fits = |len: usize, stride: usize, rows: usize, width: usize| {
        stride >= width
            && stride
                .checked_mul(rows - 1)
                .and_then(|span| span.checked_add(width))
                .is_some_and(|span| span <= len)
    };
    fits(luma_len, luma_stride, 8, WIDTH)
        && chroma.is_none_or(|planes| {
            planes
                .into_iter()
                .all(|(len, stride)| fits(len, stride, 4, WIDTH / 2))
        })
}

#[expect(clippy::inline_always, reason = "measured CDEF hot path")]
#[inline(always)]
fn segment_with<S: SimdToken, Q: QuadLanes<S>, T: crate::ReconSample>(
    simd: S,
    quads: Q,
    segment: &CdefLumaSegment,
    unit: &CdefUnitFilters,
    blocks: [CdefSegmentBlock; CDEF_SEGMENT_BLOCKS],
    fill_flat: [bool; 3],
    ((luma_out, luma_stride), mut chroma): CdefSegmentOutput<'_, T>,
) -> bool {
    let chroma_dims = chroma
        .as_ref()
        .map(|(_, [(u, us), (v, vs)])| [(u.len(), *us), (v.len(), *vs)]);
    if !segment_output_fits(luma_out.len(), luma_stride, chroma_dims) {
        return false;
    }
    let shift = unit.luma[0].filter.coeff_shift;
    for (block, filters) in blocks.into_iter().enumerate() {
        let chroma_block = chroma.as_mut().filter(|_| filters.chroma);
        if !filters.luma && chroma_block.is_none() {
            continue;
        }
        let (Some(luma), Some([least, greatest])) = (segment.scratch(block), segment.range(block))
        else {
            return false;
        };
        let packed = segment.padded_block_bytes(block);
        let use_range = filters.luma && unit.luma_active;
        let luma_flat = use_range && least == greatest;
        let (y_dir, var) = if !unit.directions || luma_flat {
            (0, 0)
        } else if segment.has_pad {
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
        if use_range {
            let Some(out) = luma_out.get_mut(8 * block..) else {
                return false;
            };
            let written = if luma_flat {
                !fill_flat[0] || fill_rows(out, luma_stride, 8, least).is_some()
            } else if y_plan.filter.pri_str == 0 && y_plan.filter.sec_str == 0 {
                !fill_flat[0]
                    || copy_unfiltered_luma(segment.has_pad, luma, packed, out, luma_stride)
            } else if segment.has_pad {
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
            let Some(pad) = pair.block(block) else {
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

/// Fills the first `side` samples of `side` rows of `rows`, `stride` apart,
/// with `value`.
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

/// Copies the unfiltered 8x8 luma interior of a segment block into `rows`.
#[inline(never)]
fn copy_unfiltered_luma<T: crate::ReconSample>(
    has_pad: bool,
    luma: &[u16; CDEF_SEGMENT_BLOCK_AREA],
    packed: Option<&[u8; LUMA_PADDED_BYTES]>,
    rows: &mut [T],
    stride: usize,
) -> bool {
    if has_pad {
        for row in 0..8 {
            let start = (row + TAP_REACH) * CDEF_SEGMENT_STRIDE + TAP_REACH;
            let (Some(src), Some(dst)) = (
                luma.get(start..).and_then(<[u16]>::first_chunk::<8>),
                rows.get_mut(row * stride..).and_then(|r| r.get_mut(..8)),
            ) else {
                return false;
            };
            if let Some(dst) = T::u16_slice_mut(dst).and_then(<[u16]>::first_chunk_mut::<8>) {
                *dst = *src;
            } else if let Some(dst) = T::u8_slice_mut(dst) {
                for (d, &s) in dst.iter_mut().zip(src) {
                    *d = s as u8;
                }
            } else {
                for (d, &s) in dst.iter_mut().zip(src) {
                    let Ok(v) = T::try_from_u16(s) else {
                        return false;
                    };
                    *d = v;
                }
            }
        }
        return true;
    }
    let (Some(bytes), Some(rows)) = (packed, T::u8_slice_mut(rows)) else {
        return false;
    };
    copy_unfiltered_luma_bytes(bytes, rows, stride)
}

/// Writes the interleaved chroma pair `output` of
/// `cdef_filter_block_chroma_pair` into the four rows of the U and V `planes`
/// using the caller's startup-selected SIMD backend `backend`; `false` when a
/// plane cannot hold them.
pub fn cdef_publish_chroma_pair_with<T: crate::ReconSample>(
    backend: SimdBackend,
    output: &[u16; CDEF_PAIR_OUTPUT],
    planes: [(&mut [T], usize); 2],
) -> bool {
    splot_core::with_simd!(backend, simd => publish_pair(simd, output, planes)).is_some()
}

/// Writes the interleaved chroma pair `output` into the four rows of the U
/// and V `planes`. It loads `output` one 8-lane row at a time, as the
/// kernels store it, so that each load forwards from one store.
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

/// [`store_quad`] of 16 `u16` lanes into `T` rows.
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

/// Stores the rows of a 4x4 block in their lane `order`, `stride` apart.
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
        let mut state = seed;
        (0..len)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                value(state)
            })
            .collect()
    }

    fn window_bounds(window: impl Iterator<Item = u16>) -> [u16; 2] {
        window.fold([u16::MAX, 0], |[min, max], sample| {
            [min.min(sample), max.max(sample)]
        })
    }

    #[test]
    fn luma_gather_records_each_block_window_range() {
        let (width, stride) = (44, 48);
        let samples = noise(stride * 14, 0x2468_ace1, |state| (state >> 22) as u16);
        let mut segment = CdefLumaSegment::default();
        assert!(segment.gather(&samples, width, stride, (4, 3)));
        for block in 0..CDEF_SEGMENT_BLOCKS {
            let window = (1..13).flat_map(|y| {
                let start = y * stride + 2 + 8 * block;
                samples[start..start + 12].iter().copied()
            });
            assert_eq!(
                segment.range(block),
                Some(window_bounds(window)),
                "block {block}"
            );
        }
        for row in 0..12 {
            let start = (row + 1) * stride + 2;
            assert_eq!(
                &segment.pad[row * CDEF_SEGMENT_STRIDE..(row + 1) * CDEF_SEGMENT_STRIDE],
                &samples[start..start + CDEF_SEGMENT_STRIDE]
            );
        }
    }

    /// The plane of squares `x^2` makes each block's range depend on where its
    /// window starts, and either plane may hold the larger range.
    #[test]
    fn pair_gather_records_each_block_plane_range() {
        let stride = 24;
        let random = noise(stride * 10, 0x1357_9bdf, |state| {
            300 + ((state >> 13) % 40) as u16
        });
        let square: Vec<u16> = (0..stride * 10)
            .map(|index| 300 + ((index % stride) * (index % stride)) as u16)
            .collect();
        for (u, v) in [(&random, &square), (&square, &random)] {
            let mut segment = CdefPairSegment::default();
            assert!(segment.gather(u, v, stride, stride, (3, 3)));
            for block in 0..CDEF_SEGMENT_BLOCKS {
                let plane_range = |samples: &[u16]| {
                    let [min, max] = window_bounds((1..9).flat_map(|y| {
                        let start = y * stride + 1 + 4 * block;
                        samples[start..start + 8].iter().copied()
                    }));
                    max - min
                };
                assert_eq!(
                    segment.range(block),
                    Some(plane_range(u).max(plane_range(v))),
                    "block {block}"
                );
            }
            for row in 0..8 {
                for col in 0..PAIR_SPAN {
                    let start = (row + 1) * stride + 1 + col;
                    let lanes = &segment.pad[row * CDEF_PAIR_SEGMENT_STRIDE + 2 * col..][..2];
                    assert_eq!(lanes, [u[start], v[start]]);
                }
            }
        }
    }

    #[test]
    fn gather_outside_the_rows_fails_with_full_ranges() {
        let (width, stride) = (44, 48);
        let samples = vec![7u16; stride * 14];
        let mut luma = CdefLumaSegment::default();
        let mut pair = CdefPairSegment::default();
        for (luma_width, origin, len) in [
            (width, (1, 3), samples.len()),
            (width, (4, 1), samples.len()),
            (width, (11, 3), samples.len()),
            (width, (4, 3), 405),
            (width, (4, usize::MAX / 8), samples.len()),
            (usize::MAX, (usize::MAX, 3), samples.len()),
        ] {
            assert!(luma.gather(&samples, width, stride, (4, 3)));
            assert_eq!(luma.range(0), Some([7, 7]));
            assert!(!luma.gather(&samples[..len], luma_width, stride, origin));
            assert_eq!(luma.range(3), Some([0, u16::MAX]), "{origin:?}");
            assert!(pair.gather(&samples, &samples, 24, stride, (3, 3)));
            assert_eq!(pair.range(0), Some(0));
            assert!(!pair.gather(&samples, &samples[..len], 24, stride, origin));
            assert_eq!(pair.range(3), Some(u16::MAX), "{origin:?}");
        }
        assert!(!luma.gather(&samples, width, usize::MAX / 4, (4, 3)));
        assert!(!pair.gather(&samples, &samples, 24, usize::MAX / 4, (3, 3)));
        for narrow in [0, width - 1] {
            assert!(!luma.gather(&samples, width, narrow, (4, 3)));
        }
        for narrow in [0, 23] {
            assert!(!pair.gather(&samples, &samples, 24, narrow, (3, 3)));
        }
    }

    /// The in-lane AVX2 row order of the 32-lane kernel filters like the
    /// portable one.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn wide8_lane_orders_agree() {
        let Some(avx2) = crate::test_backend().avx2_token() else {
            return;
        };
        for seed in 0..4 {
            let luma = noise(48 * 14, 0x2545_f491 ^ seed, |state| (state >> 24) as u16);
            let chroma = noise(24 * 10, 0x6c07_8965 ^ seed, |state| (state >> 24) as u16);
            let (mut segment, mut pair) = (CdefLumaSegment::default(), CdefPairSegment::default());
            assert!(segment.gather(&luma, 44, 48, (4, 3)));
            assert!(pair.gather(&chroma, &chroma, 24, 24, (3, 3)));
            let (luma8, chroma8): (Vec<u8>, Vec<u8>) = (
                luma.iter().map(|&v| v as u8).collect(),
                chroma.iter().rev().map(|&v| v as u8).collect(),
            );
            let (mut segment8, mut pair8) =
                (CdefLumaSegment::default(), CdefPairSegment::default());
            assert!(segment8.gather(&luma8, 44, 48, (4, 3)));
            assert!(pair8.gather(&luma8[..240], &chroma8, 24, 24, (3, 3)));
            for (dir, (pri_str, sec_str)) in
                (0..8).zip([(4, 2), (21, 0), (0, 10), (12, 8)].iter().cycle())
            {
                let filter = CdefFilterPlan::new(CdefBlockFilter {
                    pri_str: *pri_str,
                    sec_str: *sec_str,
                    damping: 3 + dir as i32 % 4,
                    dir,
                    coeff_shift: 0,
                });
                assert!(filter.wide8);
                for block in 0..CDEF_SEGMENT_BLOCKS {
                    let (Some(luma), Some(chroma)) = (segment.block(block), pair.block(block))
                    else {
                        unreachable!("blocks below CDEF_SEGMENT_BLOCKS exist");
                    };
                    let range = Some([0, 1000]);
                    let (mut ordered, mut packed) = ([0u16; 64], [0u16; 64]);
                    assert!(luma_segment_with(
                        avx2,
                        Ordered,
                        (luma, None),
                        range,
                        &filter,
                        (&mut ordered, 8)
                    ));
                    assert!(luma_segment_with(
                        avx2,
                        InLane,
                        (luma, None),
                        range,
                        &filter,
                        (&mut packed, 8)
                    ));
                    assert_eq!(ordered, packed, "luma block {block}, {filter:?}");
                    let (mut ordered, mut packed) = ([0; CDEF_PAIR_OUTPUT], [0; CDEF_PAIR_OUTPUT]);
                    assert!(pair_segment_with(
                        avx2,
                        Ordered,
                        (chroma, None),
                        1000,
                        &filter,
                        &mut ordered
                    ));
                    assert!(pair_segment_with(
                        avx2,
                        InLane,
                        (chroma, None),
                        1000,
                        &filter,
                        &mut packed
                    ));
                    assert_eq!(ordered, packed, "chroma block {block}, {filter:?}");
                    let (Some(luma), Some(chroma)) = (segment8.block(block), pair8.block(block))
                    else {
                        unreachable!("blocks below CDEF_SEGMENT_BLOCKS exist");
                    };
                    let (luma_bytes, chroma_bytes) =
                        (segment8.block_bytes(block), pair8.block_bytes(block));
                    assert!(luma_bytes.is_some() && chroma_bytes.is_some());
                    let mut lanes = [[0u16; 64]; 3];
                    for (out, (quads, bytes)) in lanes.iter_mut().zip([
                        (true, None),
                        (true, luma_bytes),
                        (false, luma_bytes),
                    ]) {
                        assert!(if quads {
                            luma_segment_with(avx2, InLane, (luma, bytes), range, &filter, (out, 8))
                        } else {
                            luma_segment_with(
                                avx2,
                                Ordered,
                                (luma, bytes),
                                range,
                                &filter,
                                (out, 8),
                            )
                        });
                    }
                    assert!(
                        lanes[1] == lanes[0] && lanes[2] == lanes[0],
                        "luma bytes {filter:?}"
                    );
                    let mut lanes = [[0u16; CDEF_PAIR_OUTPUT]; 3];
                    for (out, (quads, bytes)) in lanes.iter_mut().zip([
                        (true, None),
                        (true, chroma_bytes),
                        (false, chroma_bytes),
                    ]) {
                        assert!(if quads {
                            pair_segment_with(avx2, InLane, (chroma, bytes), 1000, &filter, out)
                        } else {
                            pair_segment_with(avx2, Ordered, (chroma, bytes), 1000, &filter, out)
                        });
                    }
                    assert!(
                        lanes[1] == lanes[0] && lanes[2] == lanes[0],
                        "chroma bytes {filter:?}"
                    );
                }
            }
        }
    }

    /// § 7.18.3 of the `w`x`h` block at `(x, y)` of `plane` (`stride` wide),
    /// every tap available, one sample at a time.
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
        let mut out = Vec::new();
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
                    for (sign_index, sign) in [-1isize, 1].into_iter().enumerate() {
                        taps.primary[k][sign_index] = fetch(filter.dir, k, sign);
                        for (off, dir_off) in [6usize, 2].into_iter().enumerate() {
                            taps.secondary[k][sign_index][off] =
                                fetch(filter.dir + dir_off, k, sign);
                        }
                    }
                }
                let value = cdef_filter_sample(
                    &taps,
                    filter.pri_str,
                    filter.sec_str,
                    filter.damping,
                    filter.coeff_shift,
                );
                out.push(value as u16);
            }
        }
        out
    }

    /// [`cdef_filter_rows_u8_quad`] of block `block` of `segment` in the
    /// lane order `quads`, into 8-bit and 16-bit rows.
    fn u8_quad<S: SimdToken, Q: QuadLanes<S>>(
        simd: S,
        quads: Q,
        segment: &CdefLumaSegment,
        block: usize,
        plan: &CdefFilterPlan,
    ) -> ([u16; 64], [u8; 64]) {
        const STRIDE: usize = CDEF_SEGMENT_STRIDE;
        const SPAN: usize = 7 * STRIDE + 8;
        const AREA: usize = CDEF_SEGMENT_BLOCK_AREA;
        let (Some(pad), Some([base, max])) = (segment.block(block), segment.range(block)) else {
            unreachable!("blocks below CDEF_SEGMENT_BLOCKS exist");
        };
        let (mut wide, mut narrow) = ([0u16; 64], [0u8; 64]);
        let inputs = (pad, plan, base, &CDEF_SEGMENT_TAP_STARTS);
        macro_rules! quad {
            ($out:expr, $signed:ident) => {
                assert!(
                    cdef_by_families!(
                        plan.filter,
                        cdef_filter_rows_u8_quad::<S, Q, _, STRIDE, 2, 8, SPAN, AREA, $signed>(
                            simd,
                            quads,
                            inputs,
                            ($out, 8)
                        ),
                        Some(())
                    )
                    .is_some()
                );
            };
        }
        if max - base <= 127 {
            quad!(&mut wide, QUAD_SIGNED);
        } else {
            quad!(&mut wide, QUAD_REBASED);
        }
        if wide.iter().all(|&sample| sample <= 255) {
            if max - base <= 127 {
                quad!(&mut narrow, QUAD_SIGNED);
            } else {
                quad!(&mut narrow, QUAD_REBASED);
            }
        }
        (wide, narrow)
    }

    /// The 32-lane `u8` kernel matches § 7.18 one sample at a time in both
    /// lane orders, for every strength and damping it admits, on windows
    /// spanning up to 255 above their least sample: random, flat at the
    /// greatest 10-bit sample, and alternating between the window bounds.
    #[test]
    fn u8_quad_matches_the_per_sample_filter() {
        type Value = Box<dyn Fn(u32, usize) -> u16>;
        let inputs: [(u32, Value); 6] = [
            (0, Box::new(|state, _| (state >> 24) as u16)),
            (2, Box::new(|state, _| 300 + (state >> 24) as u16)),
            (2, Box::new(|state, _| 1023 - (state >> 29) as u16)),
            (2, Box::new(|_, parity| 1023 - 255 * parity as u16)),
            (2, Box::new(|_, parity| 1023 - 127 * parity as u16)),
            (0, Box::new(|_, parity| 255 * parity as u16)),
        ];
        let mut checked = 0;
        for (seed, (coeff_shift, value)) in inputs.iter().enumerate() {
            let luma = noise(48 * 14, 0x7f4a_7c15 ^ seed as u32, |state| {
                (state >> 16) as u16
            })
            .into_iter()
            .enumerate()
            .map(|(at, state)| value(u32::from(state) << 16, (at % 48 / 3 + at / 48) & 1))
            .collect::<Vec<u16>>();
            let mut segment = CdefLumaSegment::default();
            assert!(segment.gather(&luma, 44, 48, (4, 3)));
            for pri_str in 0..64 {
                for sec_str in [0, 1, 2, 4, 8, 16, 31] {
                    for damping in 2..=8 {
                        let dir = (pri_str + sec_str + damping) as usize % 8;
                        let filter = CdefBlockFilter {
                            pri_str,
                            sec_str,
                            damping,
                            dir,
                            coeff_shift: *coeff_shift,
                        };
                        if !cdef_u8_lanes_fit(&filter)
                            || sec_str >= 32
                            || (pri_str == 0 && sec_str == 0)
                        {
                            continue;
                        }
                        let plan = CdefFilterPlan::new(filter);
                        for block in 0..CDEF_SEGMENT_BLOCKS {
                            let want =
                                reference_block(&luma, 48, (4 + 8 * block, 3), (8, 8), &filter);
                            let mut results = Vec::new();
                            #[cfg(target_arch = "x86_64")]
                            if let Some(avx2) = crate::test_backend().avx2_token() {
                                results.push(u8_quad(avx2, InLane, &segment, block, &plan));
                                results.push(u8_quad(avx2, Ordered, &segment, block, &plan));
                            }
                            fearless_simd::dispatch!(fearless_simd::Level::baseline(), simd => results
                                .push(u8_quad(simd, Ordered, &segment, block, &plan)));
                            for (wide, narrow) in results {
                                assert_eq!(wide[..], want[..], "{filter:?} block {block}");
                                if want.iter().all(|&sample| sample <= 255) {
                                    let narrow = narrow.map(u16::from);
                                    assert_eq!(narrow[..], want[..], "u8 {filter:?}");
                                }
                                checked += 1;
                            }
                        }
                    }
                }
            }
        }
        assert!(checked > 10_000);
    }

    /// The segment filter matches § 7.18 one sample at a time for every
    /// strength set, damping and block pattern, on noise of every spread
    /// (flat, linear, clamped and general windows), at both bit depths.
    #[test]
    fn segment_filter_matches_the_per_sample_filter() {
        let (width, stride) = (44, 48);
        let sets = [
            (4, 2, 3, 1, 4),
            (15, 4, 15, 4, 6),
            (0, 1, 0, 0, 3),
            (7, 0, 0, 2, 5),
            (1, 1, 2, 4, 3),
            (0, 0, 5, 0, 4),
            (9, 2, 0, 1, 6),
        ];
        let patterns = [
            [(true, true); 4],
            [(true, false), (false, true), (false, false), (true, true)],
            [(false, false); 4],
        ];
        for (seed, (coeff_shift, spread)) in [
            (0, 1),
            (0, 4),
            (0, 40),
            (0, 255),
            (2, 3),
            (2, 60),
            (2, 1023),
        ]
        .into_iter()
        .enumerate()
        {
            let max = (256u32 << coeff_shift) - 1;
            let value = |state: u32| {
                let base = (max / 2).saturating_sub(spread / 2);
                ((base + (state >> 8) % (spread + 1)).min(max)) as u16
            };
            let mut luma = noise(stride * 14, 0x1234 + seed as u32, value);
            let flat = luma[stride + 26];
            for row in 1..13 {
                luma[row * stride + 26..row * stride + 38].fill(flat);
            }
            let u = noise(24 * 10, 0x5678 + seed as u32, value);
            let v = noise(24 * 10, 0x9abc + seed as u32, value);
            let (mut segment, mut pair) = (CdefLumaSegment::default(), CdefPairSegment::default());
            let bytes = |plane: &[u16]| plane.iter().map(|&s| s as u8).collect::<Vec<u8>>();
            let (luma8, u8_, v8) = (bytes(&luma), bytes(&u), bytes(&v));
            for (y_pri, y_sec, uv_pri, uv_sec, damping) in sets {
                for uv_dir in [CDEF_UV_DIR[1][1], CDEF_UV_DIR[0][1]] {
                    let strengths = CdefStrengths {
                        y_pri,
                        y_sec,
                        uv_pri,
                        uv_sec,
                        damping,
                        coeff_shift,
                        uv_dir,
                    };
                    let unit = CdefUnitFilters::new(&strengths);
                    for pattern in patterns {
                        let blocks =
                            pattern.map(|(luma, chroma)| CdefSegmentBlock { luma, chroma });
                        let mut want = ([7u16; 40 * 8], [7u16; 20 * 4], [7u16; 20 * 4]);
                        for (block, flags) in blocks.into_iter().enumerate() {
                            let input = core::array::from_fn(|i| {
                                core::array::from_fn(|j| {
                                    let sample = luma[(3 + i) * stride + 4 + 8 * block + j];
                                    i32::from(sample >> coeff_shift) - 128
                                })
                            });
                            let (y_dir, var) = if y_pri == 0 && uv_pri == 0 {
                                (0, 0)
                            } else {
                                cdef_direction(&input)
                            };
                            let [y_filter, uv_filter] = strengths.filters(y_dir, var);
                            let write =
                                |out: &mut [u16],
                                 out_stride: usize,
                                 w: usize,
                                 samples: Vec<u16>| {
                                    for (row, lanes) in samples.chunks(w).enumerate() {
                                        for (dst, &src) in
                                            out[row * out_stride..][..w].iter_mut().zip(lanes)
                                        {
                                            *dst = src;
                                        }
                                    }
                                };
                            if flags.luma && (y_pri != 0 || y_sec != 0) {
                                let samples = reference_block(
                                    &luma,
                                    stride,
                                    (4 + 8 * block, 3),
                                    (8, 8),
                                    &y_filter,
                                );
                                write(&mut want.0[8 * block..], 40, 8, samples);
                            }
                            if flags.chroma && (uv_pri != 0 || uv_sec != 0) {
                                for (plane, out) in [(&u, &mut want.1), (&v, &mut want.2)] {
                                    let samples = reference_block(
                                        plane,
                                        24,
                                        (3 + 4 * block, 3),
                                        (4, 4),
                                        &uv_filter,
                                    );
                                    write(&mut out[4 * block..], 20, 4, samples);
                                }
                            }
                        }
                        let (mut out, mut out_u, mut out_v) =
                            ([7u16; 40 * 8], [7u16; 20 * 4], [7u16; 20 * 4]);
                        assert!(segment.gather(&luma, width, stride, (4, 3)));
                        assert!(pair.gather(&u, &v, 22, 24, (3, 3)));
                        assert!(cdef_filter_segment(
                            &segment,
                            &unit,
                            blocks,
                            [true; 3],
                            (
                                (&mut out, 40),
                                Some((&pair, [(&mut out_u, 20), (&mut out_v, 20)]))
                            ),
                        ));
                        let context = format!("{strengths:?} {pattern:?} spread {spread}");
                        assert_eq!((out, out_u, out_v), want, "{context}");
                        if coeff_shift > 0 {
                            continue;
                        }
                        let (mut out8, mut u8_out, mut v8_out) =
                            ([7u8; 40 * 8], [7u8; 20 * 4], [7u8; 20 * 4]);
                        assert!(segment.gather(&luma8, width, stride, (4, 3)));
                        assert!(pair.gather(&u8_, &v8, 22, 24, (3, 3)));
                        assert!(cdef_filter_segment(
                            &segment,
                            &unit,
                            blocks,
                            [true; 3],
                            (
                                (&mut out8, 40),
                                Some((&pair, [(&mut u8_out, 20), (&mut v8_out, 20)]))
                            ),
                        ));
                        let wide =
                            |bytes: &[u8]| bytes.iter().map(|&b| u16::from(b)).collect::<Vec<_>>();
                        assert_eq!(
                            (wide(&out8), wide(&u8_out), wide(&v8_out)),
                            (Vec::from(want.0), Vec::from(want.1), Vec::from(want.2)),
                            "8-bit {context}"
                        );
                    }
                }
            }
        }
    }

    /// The segment filter writes what its per-block parts write, for
    /// skipped, lossless, flat and filtered blocks.
    #[test]
    fn segment_filter_matches_its_blocks() {
        let (width, stride) = (44, 48);
        let mut luma = noise(stride * 14, 0x3c6e_f372, |state| 60 + (state >> 26) as u16);
        for row in 1..13 {
            luma[row * stride + 26..row * stride + 38].fill(90);
        }
        let chroma = noise(24 * 10, 0x1f83_d9ab, |state| 40 + (state >> 27) as u16);
        let (mut segment, mut pair) = (CdefLumaSegment::default(), CdefPairSegment::default());
        assert!(segment.gather(&luma[..stride * 14], width, stride, (4, 3)));
        assert!(pair.gather(&chroma, &chroma[2..], 22, 24, (3, 3)));
        let strengths = CdefStrengths {
            y_pri: 6,
            y_sec: 2,
            uv_pri: 3,
            uv_sec: 1,
            damping: 4,
            coeff_shift: 0,
            uv_dir: CDEF_UV_DIR[1][1],
        };
        let blocks = [(true, true), (false, true), (true, false), (true, true)]
            .map(|(luma, chroma)| CdefSegmentBlock { luma, chroma });
        let (mut out, mut u, mut v) = ([7u16; 40 * 8], [7u16; 20 * 4], [7u16; 20 * 4]);
        assert!(cdef_filter_segment(
            &segment,
            &CdefUnitFilters::new(&strengths),
            blocks,
            [true; 3],
            ((&mut out, 40), Some((&pair, [(&mut u, 20), (&mut v, 20)]))),
        ));
        let (mut want, mut want_u, mut want_v) = ([7u16; 40 * 8], [7u16; 20 * 4], [7u16; 20 * 4]);
        for (block, filters) in blocks.into_iter().enumerate() {
            let (Some(pad), Some([least, greatest])) = (segment.block(block), segment.range(block))
            else {
                unreachable!("blocks below CDEF_SEGMENT_BLOCKS exist");
            };
            let flat = filters.luma && least == greatest;
            let (y_dir, var) = if flat {
                (0, 0)
            } else {
                cdef_direction_with_stride::<CDEF_SEGMENT_STRIDE, CDEF_SEGMENT_BLOCK_AREA>(
                    crate::test_backend(),
                    pad,
                    0,
                )
            };
            let [y_filter, uv_filter] = strengths.filters(y_dir, var);
            if flat {
                for row in 0..8 {
                    want[row * 40 + 8 * block..][..8].fill(pad[0]);
                }
            } else if filters.luma {
                assert!(cdef_filter_block_segment(
                    &segment,
                    block,
                    &y_filter,
                    true,
                    &mut want[8 * block..],
                    40
                ));
            }
            if filters.chroma {
                let mut lanes = [0u16; CDEF_PAIR_OUTPUT];
                assert!(cdef_filter_block_chroma_pair_segment(
                    &pair, block, &uv_filter, &mut lanes
                ));
                for row in 0..4 {
                    for col in 0..4 {
                        want_u[row * 20 + 4 * block + col] = lanes[row * 8 + 2 * col];
                        want_v[row * 20 + 4 * block + col] = lanes[row * 8 + 2 * col + 1];
                    }
                }
            }
        }
        assert_eq!(segment.range(3).map(|[min, max]| min == max), Some(true));
        assert_eq!(out, want);
        assert_eq!((u, v), (want_u, want_v));
        let short = &mut [0u16; 40 * 7 + 31];
        assert!(!cdef_filter_segment(
            &segment,
            &CdefUnitFilters::new(&strengths),
            blocks,
            [true; 3],
            ((short, 40), None),
        ));
    }

    /// Bytes-only gathers filter every block like full gathers, flat windows included.
    #[test]
    fn bytes_only_segments_match_full_gathers() {
        let (width, stride) = (44, 48);
        let mut luma: Vec<u8> = noise(stride * 14, 0x51ed_270b, |state| (state >> 24) as u16)
            .into_iter()
            .map(|sample| sample as u8)
            .collect();
        for row in 1..13 {
            luma[row * stride + 10..row * stride + 22].fill(77);
        }
        let mut chroma: Vec<u8> = noise(24 * 10, 0x2c1b_3c6d, |state| (state >> 24) as u16)
            .into_iter()
            .map(|sample| sample as u8)
            .collect();
        for row in 1..9 {
            chroma[row * 24 + 5..row * 24 + 14].fill(211);
        }
        let mut pair = CdefPairSegment::default();
        let mut packed_pair = CdefPairSegment::default();
        assert!(pair.gather(&chroma, &chroma[1..], 22, 24, (3, 3)));
        assert!(packed_pair.gather_bytes_with(
            crate::test_backend(),
            &chroma,
            &chroma[1..],
            22,
            24,
            (3, 3)
        ));
        assert_eq!(packed_pair.ranges, pair.ranges);
        assert_eq!(packed_pair.range(1), Some(0));
        for (y_pri, y_sec, uv_pri, uv_sec, damping) in [
            (15, 4, 15, 4, 6),
            (3, 0, 0, 2, 3),
            (0, 1, 7, 0, 5),
            (9, 2, 2, 1, 4),
        ] {
            let strengths = CdefStrengths {
                y_pri,
                y_sec,
                uv_pri,
                uv_sec,
                damping,
                coeff_shift: 0,
                uv_dir: CDEF_UV_DIR[1][1],
            };
            let unit = CdefUnitFilters::new(&strengths);
            assert!(unit.luma_bytes_suffice());
            assert!(unit.chroma_bytes_suffice());
            let blocks = [CdefSegmentBlock {
                luma: true,
                chroma: true,
            }; CDEF_SEGMENT_BLOCKS];
            let mut outputs = [([0u16; 40 * 8], [0u16; 20 * 4], [0u16; 20 * 4]); 2];
            for (bytes_only, (out, u, v)) in [false, true].into_iter().zip(&mut outputs) {
                let pair = if bytes_only { &packed_pair } else { &pair };
                let mut segment = CdefLumaSegment::default();
                if bytes_only {
                    assert!(segment.gather_bytes_with(
                        crate::test_backend(),
                        &luma,
                        width,
                        stride,
                        (4, 3)
                    ));
                    assert!(segment.block(0).is_none());
                } else {
                    assert!(segment.gather(&luma, width, stride, (4, 3)));
                }
                assert!(cdef_filter_segment(
                    &segment,
                    &unit,
                    blocks,
                    [true; 3],
                    ((out, 40), Some((pair, [(u, 20), (v, 20)]))),
                ));
                let (mut out8, mut u8_, mut v8) = ([0u8; 40 * 8], [0u8; 20 * 4], [0u8; 20 * 4]);
                assert!(cdef_filter_segment(
                    &segment,
                    &unit,
                    blocks,
                    [true; 3],
                    (
                        (&mut out8, 40),
                        Some((pair, [(&mut u8_, 20), (&mut v8, 20)]))
                    ),
                ));
                let same = |bytes: &[u8], wide: &[u16]| {
                    bytes.iter().map(|&b| u16::from(b)).eq(wide.iter().copied())
                };
                assert!(
                    same(&out8, out) && same(&u8_, u) && same(&v8, v),
                    "u8 output {strengths:?}"
                );
            }
            assert_eq!(outputs[0], outputs[1], "{strengths:?}");
        }
        let deep = CdefStrengths {
            coeff_shift: 2,
            ..CdefStrengths {
                y_pri: 1,
                y_sec: 1,
                uv_pri: 0,
                uv_sec: 0,
                damping: 3,
                coeff_shift: 0,
                uv_dir: CDEF_UV_DIR[1][1],
            }
        };
        assert!(!CdefUnitFilters::new(&deep).luma_bytes_suffice());
    }

    /// The kernel selection a plan derives once is the per-window one.
    #[test]
    fn filter_plans_select_the_window_modes() {
        for (pri_str, sec_str, damping) in (-2..70)
            .step_by(3)
            .flat_map(|pri| [0, 1, 2, 4, 9, 16, -1].map(|sec| (pri, sec)))
            .flat_map(|(pri, sec)| [0, 2, 3, 6, 9, 12].map(|damping| (pri, sec, damping)))
        {
            let filter = CdefBlockFilter {
                pri_str,
                sec_str,
                damping,
                dir: 0,
                coeff_shift: 0,
            };
            let plan = CdefFilterPlan::new(filter);
            for range in (0..1100).chain([65_535]) {
                assert_eq!(
                    plan.mode(range),
                    cdef_window_mode(&filter, range),
                    "{filter:?} {range}"
                );
            }
        }
    }

    #[test]
    fn blocks_past_the_segment_are_rejected() {
        let filter = CdefBlockFilter {
            pri_str: 4,
            sec_str: 2,
            damping: 6,
            dir: 1,
            coeff_shift: 2,
        };
        let (luma, pair) = (CdefLumaSegment::default(), CdefPairSegment::default());
        let (mut out, mut pair_out) = ([0u16; 64], [0u16; CDEF_PAIR_OUTPUT]);
        assert!(cdef_filter_block_segment(
            &luma,
            CDEF_SEGMENT_BLOCKS - 1,
            &filter,
            true,
            &mut out,
            8
        ));
        for block in [CDEF_SEGMENT_BLOCKS, 1 << 61, usize::MAX] {
            assert!(luma.block(block).is_none() && luma.range(block).is_none());
            assert!(pair.block(block).is_none() && pair.range(block).is_none());
            assert!(!cdef_filter_block_segment(
                &luma, block, &filter, true, &mut out, 8
            ));
            assert!(!cdef_filter_block_chroma_pair_segment(
                &pair,
                block,
                &filter,
                &mut pair_out
            ));
        }
        for (len, stride) in [(64, 7), (63, 8), (64, usize::MAX)] {
            let mut short = vec![u16::MAX; len];
            assert!(!cdef_filter_block_segment(
                &luma, 0, &filter, true, &mut short, stride
            ));
            assert!(short.iter().all(|&sample| sample == u16::MAX));
        }
    }
}
