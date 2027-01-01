// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Row segments of `CDEF_SEGMENT_BLOCKS` interior CDEF blocks, gathered once per plane, and the § 7.18.3 filters that read them.

#[cfg(target_arch = "x86_64")]
pub(crate) mod avx512;
mod byte_filter;
mod luma_bytes;
mod pair_bytes;

use super::*;
#[cfg(target_arch = "x86_64")]
use byte_filter::round_single_avx2;
use byte_filter::{
    QUAD_DIFFS, QUAD_DIFFS_I8, QUAD_REBASED, QUAD_SIGNED, cdef_filter_rows_u8_quad,
    cdef_filter_rows_wide8, cdef_quad_diffs_fit,
};
#[cfg(target_arch = "x86_64")]
use fearless_simd::Avx2;
use fearless_simd::{i8x16, i8x32, u8x32, u16x32, u64x4};
pub(crate) use luma_bytes::LUMA_PADDED_BYTES;
use luma_bytes::*;
use pair_bytes::*;

const TAP_REACH: usize = 2;
const LUMA_SEGMENT_AREA: usize = 8 * (CDEF_SEGMENT_BLOCKS - 1) + CDEF_SEGMENT_BLOCK_AREA;
const PAIR_SEGMENT_AREA: usize = 8 * (CDEF_SEGMENT_BLOCKS - 1) + CDEF_PAIR_SEGMENT_BLOCK_AREA;
const PAIR_ROWS: usize = 4 + 2 * TAP_REACH;
const PAIR_SPAN: usize = CDEF_PAIR_SEGMENT_STRIDE / 2;

#[derive(Default)]
enum Samples<const W16: usize, const W8: usize> {
    #[default]
    Empty,
    U16([u16; W16]),
    U8([u8; W8]),
}

/// The tap rows of one luma row segment of `CDEF_SEGMENT_BLOCKS` 8x8 blocks, 16-bit samples at `CDEF_SEGMENT_STRIDE` lanes per row or 8-bit samples in one window per block, and the least and greatest sample of each block's 12x12 window.
#[derive(Default)]
pub struct CdefLumaSegment {
    samples: Samples<LUMA_SEGMENT_AREA, LUMA_BYTES_AREA>,
    ranges: [[u16; 2]; CDEF_SEGMENT_BLOCKS],
}

macro_rules! run_gather {
    ($backend:expr, $call:ident($($arg:expr),* $(,)?)) => {{
        #[cfg(target_arch = "x86_64")]
        let res = if let Some(avx2) = $backend.avx2_token() {
            splot_core::in_scope!(avx2, $call(avx2, MinPos, $($arg),*))
        } else {
            splot_core::with_simd!($backend, simd => $call(simd, Reduced, $($arg),*))
        };
        #[cfg(not(target_arch = "x86_64"))]
        let res = splot_core::with_simd!($backend, simd => $call(simd, Reduced, $($arg),*));
        res
    }};
}

macro_rules! segment_gather {
    ($doc:literal, $attr:meta, $name:ident, $input:ty, $variant:ident, $area:ident, $fallback:expr, |$be:ident, $inp:ident, $w:ident, $st:ident, $buf:ident, $org:ident| $run:expr) => {
        #[doc = $doc]
        #[$attr]
        pub fn $name(
            &mut self,
            $be: SimdBackend,
            $inp: $input,
            $w: usize,
            $st: usize,
            $org: (usize, usize),
        ) -> bool {
            if !matches!(self.samples, Samples::$variant(_)) {
                self.samples = Samples::$variant([0; $area]);
            }
            let Samples::$variant($buf) = &mut self.samples else {
                return false;
            };
            let ranges = $run;
            self.ranges = ranges.unwrap_or($fallback);
            if ranges.is_none() {
                self.samples = Samples::Empty;
                return false;
            }
            true
        }
    };
}

#[inline]
fn segment_chunk<T, const N: usize>(slice: &[T], step: usize, block: usize) -> Option<&[T; N]> {
    (block < CDEF_SEGMENT_BLOCKS).then(|| slice.get(step * block..)?.first_chunk())?
}

impl CdefLumaSegment {
    segment_gather!(
        "Gathers the tap rows of one luma segment using `backend`.",
        inline,
        gather_with,
        &[u16],
        U16,
        LUMA_SEGMENT_AREA,
        [[0, u16::MAX]; CDEF_SEGMENT_BLOCKS],
        |backend, samples, width, stride, buf, origin| {
            run_gather!(
                backend,
                gather_luma_with(samples, width, stride, buf, origin)
            )
        }
    );
    segment_gather!(
        "Gathers the 8-bit tap rows of one luma segment using `backend`.",
        inline,
        gather_bytes_with,
        &[u8],
        U8,
        LUMA_BYTES_AREA,
        [[0, u16::MAX]; CDEF_SEGMENT_BLOCKS],
        |backend, samples, width, stride, buf, origin| {
            run_gather!(
                backend,
                gather_luma_bytes_with(samples, width, stride, buf, origin)
            )
        }
    );

    #[inline]
    fn block_bytes(&self, block: usize) -> Option<&[u8; LUMA_PADDED_BYTES]> {
        match &self.samples {
            Samples::U8(bytes) => segment_chunk(bytes, LUMA_BYTE_BLOCK, block),
            _ => None,
        }
    }

    /// The gathered 16-bit samples from the first tap-reach lane of block `block` on, or `None` when `block` is not below `CDEF_SEGMENT_BLOCKS` or no 16-bit gather succeeded.
    #[inline]
    pub fn block(&self, block: usize) -> Option<&[u16; CDEF_SEGMENT_BLOCK_AREA]> {
        match &self.samples {
            Samples::U16(pad) => segment_chunk(pad, 8, block),
            _ => None,
        }
    }

    /// The least and greatest sample of block `block`'s window.
    #[inline]
    pub fn range(&self, block: usize) -> Option<[u16; 2]> {
        self.ranges.get(block).copied()
    }
}

/// The tap rows of one row segment of both chroma planes, interleaved as for `cdef_filter_block_chroma_pair_with`, 16-bit samples at `CDEF_PAIR_SEGMENT_STRIDE` lanes per row or 8-bit samples in one window per block, and for each 4x4 block the larger of its two planes' window ranges (greatest minus least sample).
#[derive(Default)]
pub struct CdefPairSegment {
    samples: Samples<PAIR_SEGMENT_AREA, PAIR_BYTES_AREA>,
    ranges: [u16; CDEF_SEGMENT_BLOCKS],
}

impl CdefPairSegment {
    segment_gather!(
        "Gathers the U and V `planes` using `backend`.",
        inline,
        gather_with,
        [&[u16]; 2],
        U16,
        PAIR_SEGMENT_AREA,
        [u16::MAX; CDEF_SEGMENT_BLOCKS],
        |backend, planes, width, stride, buf, origin| {
            splot_core::with_simd!(backend, simd => gather_pair_with(simd, planes, width, stride, buf, origin))
        }
    );
    segment_gather!(
        "Gathers the 8-bit U and V `planes` using `backend`.",
        inline(never),
        gather_bytes_with,
        [&[u8]; 2],
        U8,
        PAIR_BYTES_AREA,
        [u16::MAX; CDEF_SEGMENT_BLOCKS],
        |backend, planes, width, stride, buf, origin| {
            splot_core::with_simd!(backend, simd => gather_pair_bytes_with(simd, planes, width, stride, buf, origin))
        }
    );

    #[inline]
    fn block_bytes(&self, block: usize) -> Option<&[u8; PAIR_PADDED_BYTES]> {
        match &self.samples {
            Samples::U8(bytes) => segment_chunk(bytes, PAIR_BYTE_BLOCK, block),
            _ => None,
        }
    }

    /// `CdefLumaSegment::block` for the interleaved chroma pair.
    #[inline]
    pub fn block(&self, block: usize) -> Option<&[u16; CDEF_PAIR_SEGMENT_BLOCK_AREA]> {
        match &self.samples {
            Samples::U16(pad) => segment_chunk(pad, 8, block),
            _ => None,
        }
    }

    /// The larger of block `block`'s two plane window ranges.
    #[inline]
    pub fn range(&self, block: usize) -> Option<u16> {
        self.ranges.get(block).copied()
    }
}

#[expect(clippy::inline_always, reason = "measured CDEF gather hot path")]
#[inline(always)]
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
fn gather_luma_with<S: SimdToken, R: LaneBounds<S>>(
    simd: S,
    reduce: R,
    samples: &[u16],
    width: usize,
    stride: usize,
    pad: &mut [u16; LUMA_SEGMENT_AREA],
    origin: (usize, usize),
) -> Option<[[u16; 2]; CDEF_SEGMENT_BLOCKS]> {
    const { assert!(CDEF_SEGMENT_BLOCKS == 4 && CDEF_SEGMENT_STRIDE == 36) };
    let rows = reach_rows(samples, width, stride, origin, (CDEF_SEGMENT_STRIDE, 12))?;
    let splat = |x| (u16x32::splat(simd, x), u16x8::splat(simd, x));
    let (mut min, mut max) = (splat(u16::MAX), splat(0));
    let (outputs, _) = pad.as_chunks_mut::<CDEF_SEGMENT_STRIDE>();
    for (src, dst) in rows.chunks(stride).zip(outputs) {
        let src = src.first_chunk::<CDEF_SEGMENT_STRIDE>()?;
        let head = u16x32::from_slice(simd, &src[..32]);
        let tail = u16x8::from_slice(simd, &src[28..]);
        min = (min.0.min(head), min.1.min(tail));
        max = (max.0.max(head), max.1.max(tail));
        head.store_slice(&mut dst[..32]);
        tail.store_slice(&mut dst[28..]);
    }
    let chunks = |(head, tail)| {
        let (low, high) = simd.split_u16x32(head);
        let (a, b) = simd.split_u16x16(low);
        let (c, d) = simd.split_u16x16(high);
        [a, b, c, d, tail]
    };
    Some(segment_bounds(simd, reduce, chunks(min), chunks(max)))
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
fn gather_pair_with<S: SimdToken>(
    simd: S,
    [u_samples, v_samples]: [&[u16]; 2],
    width: usize,
    stride: usize,
    pad: &mut [u16; PAIR_SEGMENT_AREA],
    origin: (usize, usize),
) -> Option<[u16; CDEF_SEGMENT_BLOCKS]> {
    const { assert!(CDEF_SEGMENT_BLOCKS == 4 && PAIR_SPAN == 20) };
    let u_rows = reach_rows(u_samples, width, stride, origin, (PAIR_SPAN, PAIR_ROWS))?;
    let v_rows = reach_rows(v_samples, width, stride, origin, (PAIR_SPAN, PAIR_ROWS))?;
    let splat = |val| [(u16x16::splat(simd, val), u16x8::splat(simd, val)); 2];
    let (mut min, mut max) = (splat(u16::MAX), splat(0));
    for ((u_row, v_row), lanes) in u_rows
        .chunks(stride)
        .zip(v_rows.chunks(stride))
        .zip(pad.as_chunks_mut::<CDEF_PAIR_SEGMENT_STRIDE>().0)
    {
        let u_row = u_row.first_chunk::<PAIR_SPAN>()?;
        let v_row = v_row.first_chunk::<PAIR_SPAN>()?;
        let u = u16x16::from_slice(simd, &u_row[..16]);
        let v = u16x16::from_slice(simd, &v_row[..16]);
        let last_u = u16x8::from_slice(simd, &u_row[12..]);
        let last_v = u16x8::from_slice(simd, &v_row[12..]);
        for (i, (a, b)) in [(u, last_u), (v, last_v)].into_iter().enumerate() {
            min[i] = (min[i].0.min(a), min[i].1.min(b));
            max[i] = (max[i].0.max(a), max[i].1.max(b));
        }
        u.zip_low(v).store_slice(&mut lanes[..16]);
        u.zip_high(v).store_slice(&mut lanes[16..32]);
        last_u.zip_high(last_v).store_slice(&mut lanes[32..]);
    }
    let chunks = |(head, tail): (u16x16<S>, u16x8<S>)| {
        let (first, second) = simd.split_u16x16(head);
        [first, second, tail]
    };
    Some(pair_ranges(simd, min.map(chunks), max.map(chunks)))
}

/// Adjacent groups of four columns share a window. Fold the low and high
/// halves of each window, then zip U and V to reduce all eight in parallel.
#[expect(clippy::inline_always, reason = "measured CDEF gather hot path")]
#[inline(always)]
fn pair_ranges<S: SimdToken>(
    simd: S,
    min: [[u16x8<S>; 3]; 2],
    max: [[u16x8<S>; 3]; 2],
) -> [u16; CDEF_SEGMENT_BLOCKS] {
    splot_core::in_scope!(simd, {
        let fold = {
            #[inline(always)]
            |[a, b, c]: [u16x8<S>; 3]| {
                let left = a.min(simd.slide_u16x8::<4>(a, b));
                let right = b.min(c);
                let (lo, hi) = (left.zip_low(right), left.zip_high(right));
                lo.zip_low(hi).min(lo.zip_high(hi)).bitcast::<u64x2<S>>()
            }
        };
        let pair = {
            #[inline(always)]
            |[a, b]: [[u16x8<S>; 3]; 2]| {
                let (a, b) = (fold(a), fold(b));
                a.zip_low(b)
                    .bitcast::<u16x8<S>>()
                    .min(a.zip_high(b).bitcast::<u16x8<S>>())
            }
        };
        let invert = |[a, b, c]: [u16x8<S>; 3]| [!a, !b, !c];
        let range = !pair([invert(max[0]), invert(max[1])]) - pair(min);
        let [a, b, c, d, ..] = range.max(simd.slide_u16x8::<4>(range, range)).to_array();
        [a, b, c, d]
    })
}

#[inline(always)]
fn pair_segment_with<S: SimdToken, Q: QuadLanes<S>>(
    simd: S,
    quads: Q,
    pad: &[u16; CDEF_PAIR_SEGMENT_BLOCK_AREA],
    range: u16,
    plan: &CdefFilterPlan,
    out: &mut [u16; CDEF_PAIR_OUTPUT],
) -> bool {
    const SPAN: usize = 3 * CDEF_PAIR_SEGMENT_STRIDE + 8;
    const AREA: usize = CDEF_PAIR_SEGMENT_BLOCK_AREA;
    const STRIDE: usize = CDEF_PAIR_SEGMENT_STRIDE;
    let starts = &CDEF_PAIR_SEGMENT_TAP_STARTS;
    let filter = &plan.filter;
    let args = (pad, 4, filter, starts, &mut out[..], 8);
    macro_rules! copy {
        () => {
            cdef_copy_centre_rows(pad, (STRIDE, 4, 4), out, 8)
        };
    }
    macro_rules! clamped {
        ($clamp:literal) => {
            cdef_by_families!(
                filter,
                cdef_filter_rows_clamped::<S, STRIDE, 4, 4, SPAN, AREA, $clamp>(simd, args),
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
    if Q::QUAD && plan.quad_diffs {
        return if plan.i8_diffs {
            cdef_by_families!(
                filter,
                cdef_filter_rows_u8_quad::<S, Q, _, STRIDE, 4, 4, SPAN, AREA, QUAD_DIFFS_I8>(
                    simd,
                    quads,
                    (pad, plan, 0, starts),
                    (out, 8)
                ),
                copy!()
            )
            .is_some()
        } else {
            cdef_by_families!(
                filter,
                cdef_filter_rows_u8_quad::<S, Q, _, STRIDE, 4, 4, SPAN, AREA, QUAD_DIFFS>(
                    simd,
                    quads,
                    (pad, plan, 0, starts),
                    (out, 8)
                ),
                copy!()
            )
            .is_some()
        };
    }
    cdef_filter_block_rows::<S, false>(
        simd,
        (pad, (STRIDE, 4, 4), filter, starts, out, 8),
        plan.i8_diffs,
    )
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
    #[inline(always)]
    fn round_single(self, simd: S, taps: i8x32<S>, scale: i16) -> i8x32<S> {
        self.narrow(simd, {
            let [low, high] = self.widen(simd, taps);
            [cdef_round(low * scale), cdef_round(high * scale)]
        })
    }

    #[inline(always)]
    fn padded_rows(self, simd: S, a: u64x4<S>, b: u64x4<S>) -> i8x32<S> {
        simd.unzip_low_u64x4(a, b).bitcast()
    }
    #[inline(always)]
    fn direction(self, simd: S, rows: [i16x8<S>; 8]) -> (usize, i32) {
        cdef_direction_rows(simd, rows)
    }
    fn clamp(self, simd: S, diff: i8x32<S>, magnitude: u8x32<S>, clip: u8x32<S>) -> i8x32<S>;
    #[cfg(target_arch = "x86_64")]
    #[inline]
    fn avx512_v4(self) -> Option<splot_core::simd::Avx512V4> {
        None
    }
}

#[derive(Clone, Copy)]
struct Ordered;

impl<S: SimdToken> QuadLanes<S> for Ordered {
    const ROWS: [usize; 4] = [0, 1, 2, 3];
    const QUAD: bool = false;

    #[inline(always)]
    fn narrow(self, simd: S, [low, high]: [i16x16<S>; 2]) -> i8x32<S> {
        simd.saturating_narrow_i16x16(low, high)
    }

    #[inline(always)]
    fn pack(self, simd: S, [low, high]: [u16x16<S>; 2]) -> u8x32<S> {
        simd.narrow_u16x16(low, high)
    }

    #[inline(always)]
    fn widen(self, simd: S, lanes: i8x32<S>) -> [i16x16<S>; 2] {
        let (low, high) = simd.widen_i8x32(lanes);
        [low, high]
    }

    #[inline(always)]
    fn clamp(self, _simd: S, diff: i8x32<S>, _magnitude: u8x32<S>, clip: u8x32<S>) -> i8x32<S> {
        let clip = clip.bitcast::<i8x32<S>>();
        diff.min(clip).max(-clip)
    }
}

#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy)]
struct InLane(Option<splot_core::simd::Avx512V4>);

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

    #[inline(always)]
    fn narrow(self, simd: Avx2, [low, high]: [i16x16<Avx2>; 2]) -> i8x32<Avx2> {
        pack_quad(simd, low, high)
    }

    #[inline(always)]
    fn pack(self, simd: Avx2, [low, high]: [u16x16<Avx2>; 2]) -> u8x32<Avx2> {
        pack_unsigned_quad(simd, low, high)
    }

    #[inline(always)]
    fn widen(self, simd: Avx2, lanes: i8x32<Avx2>) -> [i16x16<Avx2>; 2] {
        unpack_quad(simd, lanes)
    }

    #[inline(always)]
    fn round_single(self, simd: Avx2, taps: i8x32<Avx2>, scale: i16) -> i8x32<Avx2> {
        round_single_avx2(simd, taps, scale)
    }

    #[inline(always)]
    fn padded_rows(self, simd: Avx2, a: u64x4<Avx2>, b: u64x4<Avx2>) -> i8x32<Avx2> {
        unpack_padded_rows(simd, a, b)
    }

    #[inline(always)]
    fn direction(self, simd: Avx2, rows: [i16x8<Avx2>; 8]) -> (usize, i32) {
        cdef_direction_avx2(simd, rows)
    }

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

    #[inline]
    fn avx512_v4(self) -> Option<splot_core::simd::Avx512V4> {
        self.0
    }
}

#[inline(always)]
fn luma_segment_with<S: SimdToken, Q: QuadLanes<S>>(
    simd: S,
    quads: Q,
    pad: &[u16; CDEF_SEGMENT_BLOCK_AREA],
    [base, max]: [u16; 2],
    plan: &CdefFilterPlan,
    (out, out_stride): (&mut [u16], usize),
) -> bool {
    const SPAN: usize = 7 * CDEF_SEGMENT_STRIDE + 8;
    const AREA: usize = CDEF_SEGMENT_BLOCK_AREA;
    const STRIDE: usize = CDEF_SEGMENT_STRIDE;
    let starts = &CDEF_SEGMENT_TAP_STARTS;
    let filter = &plan.filter;
    let args = (pad, 8, filter, starts, &mut *out, out_stride);
    let range = i32::from(max) - i32::from(base);
    macro_rules! copy {
        () => {
            cdef_copy_centre_rows(pad, (STRIDE, 2, 8), out, out_stride)
        };
    }
    macro_rules! clamped {
        ($clamp:literal) => {
            cdef_by_families!(
                filter,
                cdef_filter_rows_clamped::<S, STRIDE, 2, 8, SPAN, AREA, $clamp>(simd, args),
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
                cdef_filter_rows_8bit::<S, STRIDE, 2, 8, SPAN, AREA>(simd, args, base),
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
        return if plan.i8_diffs {
            quad!(QUAD_DIFFS_I8, 0)
        } else {
            quad!(QUAD_DIFFS, 0)
        };
    }
    cdef_filter_block_rows::<S, false>(
        simd,
        (pad, (STRIDE, 2, 8), filter, starts, out, out_stride),
        plan.i8_diffs,
    )
    .is_some()
}

#[expect(clippy::inline_always, reason = "measured CDEF hot path")]
#[inline(always)]
fn luma_wide8_with<S: SimdToken, Q: QuadLanes<S>>(
    simd: S,
    quads: Q,
    bytes: &[u8; LUMA_PADDED_BYTES],
    range: i32,
    plan: &CdefFilterPlan,
    target: (&mut [u8], usize),
) -> bool {
    if !plan.wide8 {
        return false;
    }
    let inputs = (bytes, plan, &LUMA_BYTE_STARTS);
    macro_rules! run {
        ($mode:ident) => {
            cdef_by_families!(
                plan.filter,
                cdef_filter_rows_wide8::<S, Q, 2, 8, LUMA_BYTE_SPAN, LUMA_PADDED_BYTES, $mode>(
                    simd, quads, inputs, target
                ),
                return true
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
pub(crate) struct CdefFilterPlan {
    filter: CdefBlockFilter,
    linear_max: i16,
    clamped_max: i16,
    adj: [i8; 2],
    wide8: bool,
    u8_lanes: bool,
    i8_diffs: bool,
    quad_diffs: bool,
}

impl CdefFilterPlan {
    fn new(filter: CdefBlockFilter) -> Self {
        let (mut linear_max, mut clamped_max) = (i32::from(i16::MAX), i32::from(i16::MAX));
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
                (true, Ok(adj @ 0..15)) => (1 << adj) - 1,
                (true, _) => i32::from(i16::MAX),
            };
            linear_max = linear_max.min(linear);
            clamped_max = clamped_max.min(clamped);
        }
        Self {
            filter,
            linear_max: linear_max.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
            clamped_max: clamped_max.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
            adj: adj.map(|v| v.clamp(i32::from(i8::MIN), i32::from(i8::MAX)) as i8),
            wide8: cdef_wide8_fits(&filter),
            u8_lanes: cdef_u8_lanes_fit(&filter),
            i8_diffs: cdef_i8_diffs_fit(&filter),
            quad_diffs: cdef_quad_diffs_fit(&filter),
        }
    }

    #[expect(clippy::inline_always, reason = "measured CDEF per-block hot path")]
    #[inline(always)]
    fn mode(&self, range: i32) -> u8 {
        if range <= i32::from(self.linear_max) {
            CDEF_LINEAR
        } else if range <= i32::from(self.clamped_max) {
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
    dirs: [[u8; 8]; 2],
    luma_active: bool,
    directions: bool,
}

impl CdefUnitFilters {
    /// The filters of a unit with `strengths`.
    pub fn new(strengths: &CdefStrengths) -> Self {
        let level_var = |level: usize| if level == 0 { 0 } else { 64 << (level - 1) };
        let luma = core::array::from_fn(|level| {
            CdefFilterPlan::new(strengths.filters(0, level_var(level))[0])
        });
        let dirs = [0, 1]
            .map(|plane| core::array::from_fn(|dir| strengths.filters(dir, 64)[plane].dir as u8));
        let pri_base = strengths.y_pri << strengths.coeff_shift;
        Self {
            luma,
            chroma: CdefFilterPlan::new(strengths.filters(0, 0)[1]),
            dirs,
            luma_active: strengths.y_sec != 0 || pri_base != 0,
            directions: pri_base != 0 || strengths.uv_pri != 0,
        }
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
        luma.filter.dir = usize::from(self.dirs[0][y_dir & 7]);
        chroma.filter.dir = usize::from(self.dirs[1][y_dir & 7]);
        [luma, chroma]
    }
}

/// Which planes § 7.18.1 filters in one block of a segment: none when its luma is lossless, only `luma` when its chroma is.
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

/// Filters the `blocks` of `segment` into `output` with the filters of `unit` using the caller's startup-selected SIMD backend `backend`; `false` when a plane was not gathered from samples of type `T`, `output` is too small, or the 8-bit kernel cannot hold a strength, which no § 5.18.7.10 value reaches.
#[inline]
pub fn cdef_filter_segment_with<T: crate::ReconSample>(
    backend: SimdBackend,
    segment: &CdefLumaSegment,
    unit: &CdefUnitFilters,
    blocks: [CdefSegmentBlock; CDEF_SEGMENT_BLOCKS],
    fill_flat: [bool; 3],
    output: CdefSegmentOutput<'_, T>,
) -> bool {
    #[cfg(target_arch = "x86_64")]
    if let Some(avx2) = backend.avx2_token() {
        return segment_scope(
            avx2,
            InLane(backend.avx512_v4()),
            segment,
            unit,
            blocks,
            fill_flat,
            output,
        );
    }
    splot_core::with_simd!(backend, simd => segment_scope(
        simd, Ordered, segment, unit, blocks, fill_flat, output,
    ))
}

/// [`segment_with`] out of line, with the zero-sized tokens instead of the backend so that no argument register holds an unused value.
#[inline(never)]
fn segment_scope<S: SimdToken, Q: QuadLanes<S>, T: crate::ReconSample>(
    simd: S,
    quads: Q,
    segment: &CdefLumaSegment,
    unit: &CdefUnitFilters,
    blocks: [CdefSegmentBlock; CDEF_SEGMENT_BLOCKS],
    fill_flat: [bool; 3],
    output: CdefSegmentOutput<'_, T>,
) -> bool {
    splot_core::in_scope!(
        simd,
        segment_with(simd, quads, segment, unit, blocks, fill_flat, output)
    )
}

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
    const WIDTH: usize = 8 * CDEF_SEGMENT_BLOCKS;
    let eight_bit = const { size_of::<T>() == 1 };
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
    let has_chroma = chroma.is_some();
    // All searches run first: they overlap, and no filter waits for its tap offsets.
    let mut directions = [(0, 0); CDEF_SEGMENT_BLOCKS];
    for (block, filters) in blocks.into_iter().enumerate() {
        let [least, greatest] = segment.ranges[block];
        let flat = filters.luma && unit.luma_active && least == greatest;
        let filtered = filters.luma || (has_chroma && filters.chroma);
        if !unit.directions || flat || !filtered {
            continue;
        }
        let rows = if eight_bit {
            let Some(bytes) = segment.block_bytes(block) else {
                return false;
            };
            direction_byte_rows(simd, bytes)
        } else {
            let Some(luma) = segment.block(block) else {
                return false;
            };
            cdef_direction_input::<_, CDEF_SEGMENT_STRIDE, _>(simd, luma, shift)
        };
        directions[block] = quads.direction(simd, rows);
    }
    for (block, filters) in blocks.into_iter().enumerate() {
        let chroma_block = chroma.as_mut().filter(|_| filters.chroma);
        if !filters.luma && chroma_block.is_none() {
            continue;
        }
        let Some([least, greatest]) = segment.range(block) else {
            return false;
        };
        let luma_flat = filters.luma && unit.luma_active && least == greatest;
        let (y_dir, var) = directions[block];
        let [y_plan, uv_plan] = unit.block(y_dir, var);
        if filters.luma && (y_plan.filter.pri_str != 0 || y_plan.filter.sec_str != 0) {
            let Some(out) = luma_out.get_mut(8 * block..) else {
                return false;
            };
            let written = if luma_flat {
                !fill_flat[0] || fill_rows(out, luma_stride, 8, least).is_some()
            } else if eight_bit {
                let (Some(bytes), Some(out)) = (segment.block_bytes(block), T::u8_slice_mut(out))
                else {
                    return false;
                };
                let range = i32::from(greatest) - i32::from(least);
                #[cfg(target_arch = "x86_64")]
                if let Some(v4) = quads.avx512_v4() {
                    crate::avx512_v4::cdef_luma_u8(v4, bytes, range, &y_plan, (out, luma_stride))
                } else {
                    luma_wide8_with(simd, quads, bytes, range, &y_plan, (out, luma_stride))
                }
                #[cfg(not(target_arch = "x86_64"))]
                luma_wide8_with(simd, quads, bytes, range, &y_plan, (out, luma_stride))
            } else {
                let (Some(luma), Some(out)) = (segment.block(block), T::u16_slice_mut(out)) else {
                    return false;
                };
                #[cfg(target_arch = "x86_64")]
                if let Some(v4) = quads.avx512_v4() {
                    crate::avx512_v4::cdef_luma_u16(
                        v4,
                        luma,
                        [least, greatest],
                        &y_plan,
                        (out, luma_stride),
                    )
                } else {
                    luma_segment_with(
                        simd,
                        quads,
                        luma,
                        [least, greatest],
                        &y_plan,
                        (out, luma_stride),
                    )
                }
                #[cfg(not(target_arch = "x86_64"))]
                luma_segment_with(
                    simd,
                    quads,
                    luma,
                    [least, greatest],
                    &y_plan,
                    (out, luma_stride),
                )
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
        let written = if eight_bit {
            let (Some(bytes), Some(u), Some(v)) = (
                pair.block_bytes(block),
                T::u8_slice_mut(u),
                T::u8_slice_mut(v),
            ) else {
                return false;
            };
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
                #[cfg(target_arch = "x86_64")]
                let filtered = if let Some(v4) = quads.avx512_v4() {
                    crate::avx512_v4::cdef_pair_u16(v4, pad, range, &uv_plan, &mut output)
                } else {
                    pair_segment_with(simd, quads, pad, range, &uv_plan, &mut output)
                };
                #[cfg(not(target_arch = "x86_64"))]
                let filtered = pair_segment_with(simd, quads, pad, range, &uv_plan, &mut output);
                filtered && publish_pair(simd, &output, [(u, *u_stride), (v, *v_stride)]).is_some()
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
#[inline]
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
#[path = "segment_tests.rs"]
mod tests;
