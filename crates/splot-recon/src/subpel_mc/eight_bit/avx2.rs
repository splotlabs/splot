// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The eight-bit unscaled § 7.13.3.18 interpolation of `super` in AVX2 lanes.

use super::super::block::{Block, Sink, Taps, Window};
use super::super::cell::{Cell, Plane, Written};
use super::super::rows::{self, Average, Out, Prep, Put};
use super::pairs;
use crate::PlaneSlice;
use core::arch::x86_64::*;
use fearless_simd::{Avx2, SimdBase, SimdFrom, i16x8, i16x16, i32x4, i32x8, u8x16, u8x32, u16x16};

pub(in crate::subpel_mc) fn fits<T>(block: &Block<'_, T>) -> bool {
    block.w >= 16 || (block.h.is_multiple_of(2) && (block.w == 4 || block.w >= 8))
}

pub(super) fn predict(t: Avx2, block: &Block<'_, u8>, sink: &mut Sink<'_>) -> bool {
    if fits(block) {
        predict_on(t, block, sink);
        true
    } else {
        false
    }
}

#[inline]
fn admits_put_cell(block: &Block<'_, u8>) -> bool {
    let size = block.w;
    let filtered = block.horizontal.is_some() || block.vertical.is_some();
    let narrow = size == 4 && block.horizontal.is_some_and(|taps| taps.count > 2);
    block.h == size && (size == 4 || size == 8) && filtered && !narrow
}

#[expect(
    clippy::inline_always,
    reason = "preserve direct cell call in byte put"
)]
#[inline(always)]
fn put_cell(t: Avx2, block: &Block<'_, u8>, output: &mut [u8], stride: usize) -> bool {
    cell::put(t, block, block.w, output, stride)
}

#[expect(
    clippy::inline_always,
    reason = "preserve direct strip call in byte put"
)]
#[inline(always)]
fn put_strips(t: Avx2, block: &Block<'_, u8>, output: &mut [u8], stride: usize) -> bool {
    put_on(t, block, output, stride);
    true
}

#[cfg(test)]
pub(in crate::subpel_mc) struct BytePutEntry {
    pub(in crate::subpel_mc) variant: &'static str,
    pub(in crate::subpel_mc) id: &'static str,
    pub(in crate::subpel_mc) isa: &'static str,
    pub(in crate::subpel_mc) required_features: &'static [&'static str],
    pub(in crate::subpel_mc) constraints: &'static str,
    pub(in crate::subpel_mc) admits: fn(&Block<'_, u8>) -> bool,
    pub(in crate::subpel_mc) call: fn(Avx2, &Block<'_, u8>, &mut [u8], usize) -> bool,
}

macro_rules! declare_byte_put {
    ($(
        $variant:literal => {
            id: $id:literal,
            isa: $isa:literal,
            features: [$($feature:literal),+ $(,)?],
            constraints: $constraints:literal,
            admits: $admits:expr,
            call: $call:expr $(,)?
        }
    ),+ $(,)?) => {
        pub(in crate::subpel_mc) fn put(t: Avx2, block: &Block<'_, u8>, output: &mut [u8], stride: usize) -> bool {
            $(
                if ($admits)(block) && ($call)(t, block, output, stride) {
                    return true;
                }
            )+
            false
        }

        #[cfg(test)]
        pub(in crate::subpel_mc) const BYTE_PUT_KERNELS: &[BytePutEntry] = &[
            $(
                BytePutEntry {
                    variant: $variant,
                    id: $id,
                    isa: $isa,
                    required_features: &[$($feature),+],
                    constraints: $constraints,
                    admits: $admits,
                    call: $call,
                },
            )+
        ];
    };
}

declare_byte_put! {
    "cell" => {
        id: "subpel.byte-put.cell.avx2",
        isa: "avx2",
        features: ["avx2"],
        constraints: "4x4|8x8 filtered; w=4 requires h_taps<=2; cell may decline",
        admits: admits_put_cell,
        call: put_cell,
    },
    "strips" => {
        id: "subpel.byte-put.strips.avx2",
        isa: "avx2",
        features: ["avx2"],
        constraints: "w>=16 or (even h and (w==4 or w>=8))",
        admits: fits,
        call: put_strips,
    },
}

#[cfg(test)]
pub(in crate::subpel_mc) fn selected_byte_put(
    t: Avx2,
    block: &Block<'_, u8>,
    stride: usize,
) -> Option<&'static BytePutEntry> {
    let mut scratch = vec![0u8; block.h * stride];
    BYTE_PUT_KERNELS
        .iter()
        .find(|entry| (entry.admits)(block) && (entry.call)(t, block, &mut scratch, stride))
}

pub(super) fn put_pair(
    t: Avx2,
    blocks: [&Block<'_, u8>; 2],
    outputs: [(&mut [u8], usize); 2],
) -> bool {
    if !fits(blocks[0]) || !fits(blocks[1]) {
        return false;
    }
    for (block, (output, stride)) in blocks.into_iter().zip(outputs) {
        let _ = put(t, block, output, stride);
    }
    true
}

pub(super) fn compound_cell<const P: usize>(
    t: Avx2,
    pairs: [[&Block<'_, u8>; 2]; P],
    forward: i32,
    outputs: [(&mut [u8], usize); P],
) -> bool {
    let mut handled = true;
    for (blocks, (output, stride)) in pairs.into_iter().zip(outputs) {
        let size = blocks[0].w;
        if !cell::compound(t, blocks, size, forward, &mut *output, stride)
            && !compound_fullpel(t, blocks, forward, output, stride)
        {
            handled = false;
        }
    }
    handled
}

pub(super) fn compound_fullpel(
    t: Avx2,
    blocks: [&Block<'_, u8>; 2],
    forward: i32,
    output: &mut [u8],
    stride: usize,
) -> bool {
    if !fits(blocks[0]) || !fits(blocks[1]) {
        return false;
    }
    let len = blocks[0].w * blocks[0].h;
    if len <= 64 {
        compound_on(t, blocks, forward, &mut [0; 64], output, stride);
    } else {
        super::super::with_compound_pred0_narrow(len, |pred0| {
            compound_on(t, blocks, forward, pred0, output, stride);
        });
    }
    true
}

pub(super) fn compound_strips<const P: usize>(
    t: Avx2,
    pairs: [[&Block<'_, u8>; 2]; P],
    forward: i32,
    outputs: [(&mut [u8], usize); P],
) -> bool {
    if !pairs
        .iter()
        .all(|blocks| fits(blocks[0]) && fits(blocks[1]))
    {
        return false;
    }
    for (blocks, (output, stride)) in pairs.into_iter().zip(outputs) {
        let _ = compound_fullpel(t, blocks, forward, output, stride);
    }
    true
}

pub(super) fn compound_windows(
    t: Avx2,
    views: [&PlaneSlice<'_, u8>; 2],
    windows: &[Window; 2],
    bounds: [[i32; 4]; 2],
    forward: i32,
    output: &mut [u8],
    stride: usize,
) -> bool {
    cell::compound_windows(t, views, windows, bounds, forward, output, stride)
}

pub(super) fn program(
    t: Avx2,
    planes: &mut [Option<Plane<'_, '_, u8>>; 2],
    shape: (usize, usize),
    cells: &[Cell],
    clip: (i32, u16),
) -> Written {
    cell::program(t, planes, shape, cells, clip)
}

const fn pair_shuffles(half_rows: bool) -> [[u8; 32]; 4] {
    let mut out = [[0; 32]; 4];
    let mut pair = 0;
    while pair < 4 {
        let mut lane = 0;
        while lane < 32 {
            let byte = lane % 16;
            let (base, output) = if half_rows {
                ((byte / 8) * 8, (byte % 8) / 2)
            } else {
                (0, byte / 2)
            };
            out[pair][lane] = (base + 2 * pair + output + byte % 2) as u8;
            lane += 1;
        }
        pair += 1;
    }
    out
}

const LANE_SHUFFLES: [[u8; 32]; 4] = pair_shuffles(false);
const HALF_SHUFFLES: [[u8; 32]; 4] = pair_shuffles(true);

pub(in crate::subpel_mc) trait RowStart:
    Copy + core::ops::Add<Output = Self> + core::ops::Mul<Output = Self> + From<u8>
{
    fn row_mut<const N: usize>(self, output: &mut [u8]) -> Option<&mut [u8; N]>;
}

impl RowStart for usize {
    #[expect(clippy::inline_always, reason = "measured subpel hot path")]
    #[inline(always)]
    fn row_mut<const N: usize>(self, output: &mut [u8]) -> Option<&mut [u8; N]> {
        output.get_mut(self..)?.first_chunk_mut::<N>()
    }
}

impl RowStart for u32 {
    #[expect(clippy::inline_always, reason = "measured subpel hot path")]
    #[inline(always)]
    fn row_mut<const N: usize>(self, output: &mut [u8]) -> Option<&mut [u8; N]> {
        let at = self as usize;
        if at + N > output.len() {
            return None;
        }
        output.get_mut(at..)?.first_chunk_mut::<N>()
    }
}

// The four-pixel strips accept full vertical filters. A square four-pixel
// cell is narrow on both axes. Both paths use the same tap-pair key.
macro_rules! shapes {
    ($key:expr, $max_h:expr, $max_v:expr, $call:ident, $decline:expr) => {
        shapes!(@ $key, $max_h, $max_v, $call, $decline, [
            0 0 0, 1 0 1, 2 0 2, 3 0 3, 4 0 4, 5 1 0, 6 1 1, 7 1 2, 8 1 3, 9 1 4,
            10 2 0, 11 2 1, 12 2 2, 13 2 3, 14 2 4, 15 3 0, 16 3 1, 17 3 2, 18 3 3,
            19 3 4, 20 4 0, 21 4 1, 22 4 2, 23 4 3, 24 4 4
        ])
    };
    (@ $key:expr, $max_h:expr, $max_v:expr, $call:ident, $decline:expr,
        [$($k:literal $h:literal $v:literal),*]) => {
        {
            let fits = |h, v| h <= $max_h && v <= $max_v;
            match $key {
                $($k if fits($h, $v) => $call!($h, $v),)*
                _ => $decline,
            }
        }
    };
}

pub(in crate::subpel_mc) mod cell;

fearless_simd::kernel!(
    #[inline]
    pub(in crate::subpel_mc) fn predict_on(t: Avx2, block: &Block<'_, u8>, sink: &mut Sink<'_>) {
        with_byte_sink!(sink, block.w, |out| strips(t, block, out));
    }
);

fearless_simd::kernel!(
    #[inline]
    fn put_on(t: Avx2, block: &Block<'_, u8>, output: &mut [u8], stride: usize) {
        strips(t, block, &mut Put { output, stride });
    }
);

fearless_simd::kernel!(
    #[inline]
    pub(in crate::subpel_mc) fn compound_on(
        t: Avx2,
        blocks: [&Block<'_, u8>; 2],
        forward: i32,
        pred0: &mut [i16],
        output: &mut [u8],
        stride: usize,
    ) {
        let w = blocks[0].w;
        let Some(pred0) = pred0.get_mut(..w * blocks[0].h) else {
            return;
        };
        strips(
            t,
            blocks[0],
            &mut Prep {
                output: &mut *pred0,
                stride: w,
            },
        );
        strips(
            t,
            blocks[1],
            &mut Average {
                pred0,
                w,
                forward,
                output,
                stride,
            },
        );
    }
);

#[inline]
#[target_feature(enable = "avx2")]
fn strips<O: LaneOut>(t: Avx2, block: &Block<'_, u8>, out: &mut O) {
    let key = 5 * pairs(block.horizontal) + pairs(block.vertical);
    macro_rules! narrow {
        ($h:literal, $v:literal) => {
            pair_block::<$h, $v, 4, O>(t, block, out)
        };
    }
    macro_rules! strip {
        ($h:literal, $v:literal) => {
            strip_block::<$h, $v, O>(t, block, out)
        };
    }
    match block.w {
        4 => shapes!(key, 2, 4, narrow, ()),
        w if w < 16 => {
            let last = w - 8;
            for col in (0..=last).step_by(last.max(1)) {
                let part = Block {
                    origin: block.origin + col,
                    w: 8,
                    ..*block
                };
                macro_rules! eight {
                    ($h:literal, $v:literal) => {
                        pair_block::<$h, $v, 8, Cols<'_, O>>(t, &part, &mut Cols(out, col))
                    };
                }
                shapes!(key, 4, 4, eight, ());
            }
        }
        _ => shapes!(key, 4, 4, strip, ()),
    }
}

struct Cols<'o, O>(&'o mut O, usize);

impl<O: Out> Out for Cols<'_, O> {
    const PUT: bool = O::PUT;
    const AVERAGE: bool = O::AVERAGE;
    type Row<'r>
        = O::Row<'r>
    where
        Self: 'r;
    type Rows<'r>
        = O::Rows<'r>
    where
        Self: 'r;
    #[expect(clippy::inline_always, reason = "measured strip-kernel row helper")]
    #[inline(always)]
    fn forward(&self) -> i32 {
        self.0.forward()
    }
    #[expect(clippy::inline_always, reason = "measured strip-kernel row helper")]
    #[inline(always)]
    fn rows(&mut self, _: usize, _: usize, n: usize) -> Option<(Self::Rows<'_>, Self::Row<'_>)> {
        self.0.rows(self.1, 8, n)
    }
}

impl<O: LaneOut> LaneOut for Cols<'_, O> {
    #[expect(clippy::inline_always, reason = "measured strip-kernel row helper")]
    #[inline(always)]
    fn row<'r>(row: Self::Row<'r>) -> Row<'r>
    where
        Self: 'r,
    {
        O::row(row)
    }
}

#[inline]
#[target_feature(enable = "avx2")]
fn weights<const P: usize>(taps: Option<&Taps>) -> ([__m256i; 4], [__m256i; 4]) {
    let (dot, words) = taps.map_or(([0; 8], [0; 4]), |taps| (taps.dot, taps.words));
    let bytes = dot.as_chunks::<2>().0;
    let bytes = core::array::from_fn(|pair| _mm256_set1_epi16(i16::from_le_bytes(bytes[pair])));
    let words = core::array::from_fn(|pair| _mm256_set1_epi32(words[pair.min(P.max(1) - 1)]));
    (bytes, words)
}

#[inline]
#[target_feature(enable = "avx2")]
fn round_pack<const S1: i32>(low: __m256i, high: __m256i) -> __m256i {
    let packed = _mm256_packs_epi32(_mm256_srai_epi32::<S1>(low), _mm256_srai_epi32::<S1>(high));
    _mm256_mulhrs_epi16(packed, _mm256_set1_epi16(1 << 14))
}

#[inline]
#[target_feature(enable = "avx2")]
fn word_value<const H: usize, const V: usize>(
    put: bool,
    words: &[__m256i; 4],
    tap: impl Fn(usize) -> __m256i,
) -> __m256i {
    let (mut low, mut high) = (_mm256_setzero_si256(), _mm256_setzero_si256());
    for (pair, &weights) in words.iter().enumerate().take(V) {
        let (a, b) = (tap(2 * pair), tap(2 * pair + 1));
        let (l, h) = (
            _mm256_madd_epi16(_mm256_unpacklo_epi16(a, b), weights),
            _mm256_madd_epi16(_mm256_unpackhi_epi16(a, b), weights),
        );
        (low, high) = if pair == 0 {
            (l, h)
        } else {
            (_mm256_add_epi32(low, l), _mm256_add_epi32(high, h))
        };
    }
    match (H > 0, put) {
        (true, true) => round_pack::<9>(low, high),
        (true, false) | (false, true) => round_pack::<5>(low, high),
        (false, false) => round_pack::<1>(low, high),
    }
}

#[inline]
#[target_feature(enable = "avx2")]
fn byte_value<const V: usize>(
    put: bool,
    bytes: &[__m256i; 4],
    tap: impl Fn(usize) -> __m256i,
) -> __m256i {
    let mut sums = _mm256_setzero_si256();
    for (pair, &weights) in bytes.iter().enumerate().take(V) {
        let pairs = _mm256_unpacklo_epi8(tap(2 * pair), tap(2 * pair + 1));
        let product = _mm256_maddubs_epi16(pairs, weights);
        sums = if pair == 0 {
            product
        } else {
            _mm256_add_epi16(sums, product)
        };
    }
    _mm256_mulhrs_epi16(sums, _mm256_set1_epi16(if put { 1 << 9 } else { 1 << 13 }))
}

#[inline]
#[target_feature(enable = "avx2")]
fn horizontal_value<const V: usize>(put: bool, sums: __m256i) -> __m256i {
    if V == 0 && put {
        _mm256_srai_epi16::<6>(_mm256_add_epi16(sums, _mm256_set1_epi16(34)))
    } else {
        _mm256_mulhrs_epi16(sums, _mm256_set1_epi16(1 << 13))
    }
}

#[inline(never)]
#[target_feature(enable = "avx2")]
fn strip_block<const H: usize, const V: usize, O: LaneOut>(
    t: Avx2,
    block: &Block<'_, u8>,
    out: &mut O,
) {
    let reach = if H > 0 { 24 } else { 16 };
    let filter = Horizontal::new::<16, H>(t, block.horizontal.unwrap_or(&SKIPPED));
    let (bytes, words) = weights::<V>(block.vertical);
    let (put, forward) = (O::PUT, out.forward());
    let line = |row: &[u8]| -> Option<__m256i> {
        let low = load16(t, row.first_chunk::<16>()?);
        if H == 0 {
            return Some(if V == 0 {
                _mm256_cvtepu8_epi16(low)
            } else {
                _mm256_permute4x64_epi64::<0b01_01_00_00>(_mm256_castsi128_si256(low))
            });
        }
        let high = load16(t, row.get(8..)?.first_chunk::<16>()?);
        let sums = filter.sums::<H>(_mm256_set_m128i(high, low));
        Some(horizontal_value::<V>(put, sums))
    };
    let vertical = |phase: usize, ring: &[__m256i; 8], next: __m256i| -> __m256i {
        let tap = |k: usize| {
            if k + 1 < 2 * V {
                ring[(phase + k) % (2 * V)]
            } else {
                next
            }
        };
        match (H, V) {
            (_, 0) if H > 0 || put => next,
            (0, 0) => _mm256_slli_epi16::<4>(next),
            (0, _) => byte_value::<V>(put, &bytes, tap),
            _ => word_value::<H, V>(put, &words, tap),
        }
    };
    let emit = |row: O::Row<'_>, values: __m256i| store16(t, O::row(row), values, forward);
    let zero = _mm256_setzero_si256();
    rows::strips::<u8, _, _, O, V>(block, out, (16, reach), zero, line, vertical, emit);
}

macro_rules! store_pair {
    ($t:expr, $c:ident, $a:expr, $b:expr, $values:expr, $forward:expr) => {{
        let (t, values) = ($t, $values);
        let low = _mm256_castsi256_si128(values);
        let high = _mm256_extracti128_si256::<1>(values);
        let halves = |a: &mut [i16], b: &mut [i16], (low, high): (__m128i, __m128i)| {
            if $c == 8 {
                for (row, lanes) in [(a, low), (b, high)] {
                    if let Some(slot) = row.first_chunk_mut::<8>() {
                        i16x8::<Avx2>::simd_from(t, lanes).store_array(slot);
                    }
                }
            } else {
                copy_pair::<4, _>(a, b, &i16x8::<Avx2>::simd_from(t, low).to_array());
            }
        };
        match ($a, $b) {
            (Row::Bytes(a), Row::Bytes(b)) => bytes_pair::<$c>(a, b, values),
            (Row::Words(a), Row::Words(b)) => {
                let lanes = u16x16::<Avx2>::simd_from(t, clip_words(values)).to_array();
                copy_pair::<$c, _>(a, b, &lanes);
            }
            (Row::Narrow(a), Row::Narrow(b)) => halves(a, b, (low, high)),
            (Row::Wide(a), Row::Wide(b)) => {
                let low = _mm256_cvtepi16_epi32(low);
                if $c == 8 {
                    let high = _mm256_cvtepi16_epi32(high);
                    for (row, lanes) in [(a, low), (b, high)] {
                        if let Some(slot) = row.first_chunk_mut::<8>() {
                            i32x8::<Avx2>::simd_from(t, lanes).store_array(slot);
                        }
                    }
                } else {
                    copy_pair::<4, _>(a, b, &i32x8::<Avx2>::simd_from(t, low).to_array());
                }
            }
            (Row::AverageNarrow(first_a, a), Row::AverageNarrow(first_b, b)) => {
                let first = if $c == 8 {
                    let lanes = |row: &[i16]| -> __m128i {
                        row.first_chunk::<8>().map_or(_mm_setzero_si128(), |lanes| {
                            i16x8::load_array_ref(t, lanes).into()
                        })
                    };
                    _mm256_set_m128i(lanes(first_b), lanes(first_a))
                } else {
                    let word = |row: &[i16]| {
                        row.first_chunk::<4>().map_or(0, |lanes| {
                            lanes
                                .iter()
                                .rev()
                                .fold(0i64, |word, &lane| word << 16 | i64::from(lane as u16))
                        })
                    };
                    _mm256_castsi128_si256(_mm_set_epi64x(word(first_b), word(first_a)))
                };
                bytes_pair::<$c>(a, b, average(first, values, $forward));
            }
            (Row::AverageWide(first_a, a), Row::AverageWide(first_b, b)) => {
                let first = if $c == 8 {
                    let packed = _mm256_packs_epi32(wide8(t, first_a), wide8(t, first_b));
                    _mm256_permute4x64_epi64::<0b11_01_10_00>(packed)
                } else {
                    let lanes = |row: &[i32]| -> __m128i {
                        row.first_chunk::<4>().map_or(_mm_setzero_si128(), |lanes| {
                            i32x4::load_array_ref(t, lanes).into()
                        })
                    };
                    _mm256_castsi128_si256(_mm_packs_epi32(lanes(first_a), lanes(first_b)))
                };
                bytes_pair::<$c>(a, b, average(first, values, $forward));
            }
            _ => {}
        }
    }};
}

#[inline(never)]
#[target_feature(enable = "avx2")]
fn pair_block<const H: usize, const V: usize, const C: usize, O: LaneOut>(
    t: Avx2,
    block: &Block<'_, u8>,
    out: &mut O,
) {
    let filter = Horizontal::new::<C, H>(t, block.horizontal.unwrap_or(&SKIPPED));
    let (bytes, words) = weights::<V>(block.vertical);
    let forward = out.forward();
    let word = |row: &[u8]| Some(i64::from_le_bytes(*row.first_chunk::<8>()?));
    let line = |a: &[u8], b: &[u8]| -> Option<__m256i> {
        let rows = if C == 8 {
            if H == 0 && V == 0 {
                return Some(_mm256_cvtepu8_epi16(_mm_set_epi64x(word(b)?, word(a)?)));
            }
            _mm256_set_m128i(
                load16(t, b.first_chunk::<16>()?),
                load16(t, a.first_chunk::<16>()?),
            )
        } else {
            if H == 0 {
                let word = |row: &[u8]| Some(i32::from_le_bytes(*row.first_chunk::<4>()?));
                let bytes = _mm_set_epi32(0, 0, word(b)?, word(a)?);
                return Some(_mm256_castsi128_si256(_mm_cvtepu8_epi16(bytes)));
            }
            _mm256_castsi128_si256(_mm_set_epi64x(word(b)?, word(a)?))
        };
        if H == 0 {
            return Some(rows);
        }
        let sums = filter.sums::<H>(rows);
        Some(horizontal_value::<V>(O::PUT, sums))
    };
    let vertical = |ring: &[__m256i; 4], next: __m256i| -> __m256i {
        let pair = |k: usize| if k < V { ring[k] } else { next };
        let tap = |k: usize| {
            if k.is_multiple_of(2) {
                pair(k / 2)
            } else if C == 8 {
                _mm256_permute2x128_si256::<0x21>(pair(k / 2), pair(k / 2 + 1))
            } else {
                _mm256_alignr_epi8::<8>(pair(k / 2 + 1), pair(k / 2))
            }
        };
        match (H, V) {
            (_, 0) if H > 0 || O::PUT => next,
            (0, 0) => _mm256_slli_epi16::<4>(next),
            (0, _) if C == 8 => byte_value::<V>(O::PUT, &bytes, tap),
            _ => word_value::<H, V>(O::PUT, &words, tap),
        }
    };
    let emit = |a: O::Row<'_>, b: O::Row<'_>, values: __m256i| {
        store_pair!(t, C, O::row(a), O::row(b), values, forward);
    };
    let zero = _mm256_setzero_si256();
    rows::pairs::<u8, _, _, O, V>(block, out, 2 * C, zero, line, vertical, emit);
}

enum Row<'r> {
    Bytes(&'r mut [u8]),
    Words(&'r mut [u16]),
    Narrow(&'r mut [i16]),
    Wide(&'r mut [i32]),
    AverageNarrow(&'r [i16], &'r mut [u8]),
    AverageWide(&'r [i32], &'r mut [u8]),
}

trait LaneOut: Out {
    fn row<'r>(row: Self::Row<'r>) -> Row<'r>
    where
        Self: 'r;
}

macro_rules! lane_outs {
    ($($out:ty => |$row:pat_param| $value:expr;)*) => {
        $(
            impl LaneOut for $out {
                #[inline(always)]
                fn row<'r>($row: Self::Row<'r>) -> Row<'r>
                where
                    Self: 'r,
                {
                    $value
                }
            }
        )*
    };
}

lane_outs! {
    Put<'_, u8> => |row| Row::Bytes(row);
    Put<'_, u16> => |row| Row::Words(row);
    Prep<'_, i16> => |row| Row::Narrow(row);
    Prep<'_, i32> => |row| Row::Wide(row);
    Average<'_, i16, u8> => |(first, row)| Row::AverageNarrow(first, row);
    Average<'_, i32, u8> => |(first, row)| Row::AverageWide(first, row);
}

#[inline]
#[target_feature(enable = "avx2")]
fn store16(t: Avx2, row: Row<'_>, values: __m256i, forward: i32) {
    let halves = [
        _mm256_castsi256_si128(values),
        _mm256_extracti128_si256::<1>(values),
    ];
    match row {
        Row::Bytes(row) => bytes16(t, row, values),
        Row::Words(row) => {
            if let Some(slot) = row.first_chunk_mut::<16>() {
                u16x16::<Avx2>::simd_from(t, clip_words(values)).store_array(slot);
            }
        }
        Row::Narrow(row) => {
            if let Some(slot) = row.first_chunk_mut::<16>() {
                i16x16::<Avx2>::simd_from(t, values).store_array(slot);
            }
        }
        Row::Wide(row) => {
            for (slot, half) in row.as_chunks_mut::<8>().0.iter_mut().zip(halves) {
                i32x8::<Avx2>::simd_from(t, _mm256_cvtepi16_epi32(half)).store_array(slot);
            }
        }
        Row::AverageNarrow(first, row) => {
            let first = first
                .first_chunk::<16>()
                .map_or(_mm256_setzero_si256(), |lanes| {
                    i16x16::load_array_ref(t, lanes).into()
                });
            bytes16(t, row, average(first, values, forward));
        }
        Row::AverageWide(first, row) => {
            let packed =
                _mm256_packs_epi32(wide8(t, first), wide8(t, first.get(8..).unwrap_or(&[])));
            let first = _mm256_permute4x64_epi64::<0b11_01_10_00>(packed);
            bytes16(t, row, average(first, values, forward));
        }
    }
}

#[inline]
#[target_feature(enable = "avx2")]
fn wide8(t: Avx2, row: &[i32]) -> __m256i {
    row.first_chunk::<8>()
        .map_or(_mm256_setzero_si256(), |lanes| {
            i32x8::load_array_ref(t, lanes).into()
        })
}

#[expect(clippy::inline_always, reason = "measured strip-kernel row helper")]
#[inline(always)]
fn copy_pair<const C: usize, T: Copy>(a: &mut [T], b: &mut [T], lanes: &[T]) {
    let offset = if C == 8 { 8 } else { 4 };
    for (row, at) in [(a, 0), (b, offset)] {
        let lanes = lanes.get(at..).and_then(<[T]>::first_chunk::<C>);
        if let (Some(slot), Some(lanes)) = (row.first_chunk_mut::<C>(), lanes) {
            *slot = *lanes;
        }
    }
}

#[inline]
#[target_feature(enable = "avx2")]
fn bytes16(t: Avx2, row: &mut [u8], values: __m256i) {
    let packed = _mm_packus_epi16(
        _mm256_castsi256_si128(values),
        _mm256_extracti128_si256::<1>(values),
    );
    if let Some(slot) = row.first_chunk_mut::<16>() {
        u8x16::<Avx2>::simd_from(t, packed).store_array(slot);
    }
}

#[inline]
#[target_feature(enable = "avx2")]
fn bytes_pair<const C: usize>(a: &mut [u8], b: &mut [u8], values: __m256i) {
    let low = _mm256_castsi256_si128(values);
    if C == 8 {
        let packed = _mm_packus_epi16(low, _mm256_extracti128_si256::<1>(values));
        if let (Some(a), Some(b)) = (a.first_chunk_mut::<8>(), b.first_chunk_mut::<8>()) {
            *a = _mm_cvtsi128_si64(packed).to_le_bytes();
            *b = _mm_extract_epi64::<1>(packed).to_le_bytes();
        }
    } else {
        let packed = _mm_packus_epi16(low, low);
        if let (Some(a), Some(b)) = (a.first_chunk_mut::<4>(), b.first_chunk_mut::<4>()) {
            *a = _mm_cvtsi128_si32(packed).to_le_bytes();
            *b = _mm_extract_epi32::<1>(packed).to_le_bytes();
        }
    }
}

#[inline]
#[target_feature(enable = "avx2")]
fn clip_words(values: __m256i) -> __m256i {
    _mm256_min_epi16(
        _mm256_max_epi16(values, _mm256_setzero_si256()),
        _mm256_set1_epi16(255),
    )
}

#[inline]
#[target_feature(enable = "avx2")]
pub(in crate::subpel_mc) fn average(first: __m256i, second: __m256i, forward: i32) -> __m256i {
    if forward == 8 {
        return _mm256_mulhrs_epi16(_mm256_add_epi16(first, second), _mm256_set1_epi16(1 << 10));
    }
    let weights = _mm256_set1_epi32((forward & 0xffff) | ((16 - forward) << 16));
    let bias = _mm256_set1_epi32(1 << 7);
    let low = _mm256_madd_epi16(_mm256_unpacklo_epi16(first, second), weights);
    let high = _mm256_madd_epi16(_mm256_unpackhi_epi16(first, second), weights);
    _mm256_packs_epi32(
        _mm256_srai_epi32::<8>(_mm256_add_epi32(low, bias)),
        _mm256_srai_epi32::<8>(_mm256_add_epi32(high, bias)),
    )
}

#[inline]
#[target_feature(enable = "avx2")]
fn load16(t: Avx2, bytes: &[u8; 16]) -> __m128i {
    u8x16::load_array_ref(t, bytes).into()
}

static SKIPPED: Taps = Taps {
    start: 0,
    count: 0,
    dot: [0; 8],
    words: [0; 4],
    full: [0; 4],
};

pub(in crate::subpel_mc) struct Horizontal {
    shuffles: [__m256i; 4],
    weights: [__m256i; 4],
}

impl Horizontal {
    #[inline]
    #[target_feature(enable = "avx2")]
    pub(in crate::subpel_mc) fn new<const W: usize, const P: usize>(t: Avx2, taps: &Taps) -> Self {
        let patterns = if W == 4 {
            &HALF_SHUFFLES
        } else {
            &LANE_SHUFFLES
        };
        Self {
            shuffles: core::array::from_fn(|pair| {
                u8x32::load_array_ref(t, &patterns[pair.min(P.max(1) - 1)]).into()
            }),
            weights: core::array::from_fn(|pair| {
                let bytes = taps.dot.as_chunks::<2>().0[pair.min(P.max(1) - 1)];
                _mm256_set1_epi16(i16::from_le_bytes(bytes))
            }),
        }
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    pub(in crate::subpel_mc) fn sums<const P: usize>(&self, bytes: __m256i) -> __m256i {
        let mut sums = _mm256_maddubs_epi16(
            _mm256_shuffle_epi8(bytes, self.shuffles[0]),
            self.weights[0],
        );
        for pair in 1..P {
            sums = _mm256_add_epi16(
                sums,
                _mm256_maddubs_epi16(
                    _mm256_shuffle_epi8(bytes, self.shuffles[pair]),
                    self.weights[pair],
                ),
            );
        }
        sums
    }
}

#[inline]
#[target_feature(enable = "avx2")]
pub(in crate::subpel_mc) fn store_rows<const W: usize, S: RowStart>(
    t: Avx2,
    output: &mut [u8],
    at: S,
    stride: S,
    values: __m256i,
) {
    let row = |row: u8| at + S::from(row) * stride;
    let packed = _mm256_packus_epi16(values, values);
    let lanes = _mm256_castsi256_si128(_mm256_permute4x64_epi64::<0b1000>(packed));
    match W {
        4 => {
            let words = [
                _mm_cvtsi128_si32(lanes),
                _mm_extract_epi32::<1>(lanes),
                _mm_extract_epi32::<2>(lanes),
                _mm_extract_epi32::<3>(lanes),
            ];
            for (index, word) in (0..).zip(words) {
                if let Some(slot) = row(index).row_mut::<4>(output) {
                    *slot = word.to_le_bytes();
                }
            }
        }
        8 => {
            let words = [_mm_cvtsi128_si64(lanes), _mm_extract_epi64::<1>(lanes)];
            for (index, word) in (0..).zip(words) {
                if let Some(slot) = row(index).row_mut::<8>(output) {
                    *slot = word.to_le_bytes();
                }
            }
        }
        _ => {
            if let Some(slot) = at.row_mut::<16>(output) {
                u8x16::<Avx2>::simd_from(t, lanes).store_array(slot);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subpel_mc::InterpolationFilter;
    use crate::subpel_mc::tests::{full_pel_params, reference_subpel};
    use std::collections::BTreeSet;

    #[test]
    fn declared_byte_put_entries_are_unique_and_fall_through_on_cell_decline() {
        let mut variants = BTreeSet::new();
        let mut ids = BTreeSet::new();
        for entry in BYTE_PUT_KERNELS {
            assert!(!entry.variant.is_empty());
            assert!(!entry.id.is_empty());
            assert!(!entry.required_features.is_empty());
            assert!(!entry.constraints.is_empty());
            assert!(
                variants.insert(entry.variant),
                "duplicate variant {}",
                entry.variant
            );
            assert!(ids.insert(entry.id), "duplicate id {}", entry.id);
        }
        let Some(token) = crate::test_backend().avx2_token() else {
            return;
        };
        let (src_w, src_h) = (12usize, 16usize);
        let input: Vec<u8> = (0..src_w * src_h)
            .map(|i| ((i * 73 + (i / src_w) * 29) & 0xff) as u8)
            .collect();
        let words: Vec<u16> = input.iter().copied().map(u16::from).collect();
        let mut params = full_pel_params(
            InterpolationFilter::Bilinear,
            4,
            4,
            3,
            4,
            src_w as i32,
            src_h as i32,
        );
        params.start_x += 320;
        params.start_y += 640;
        let window = Window::new(params.interp, 4, 4, [params.start_x, params.start_y]);
        let origin = window
            .origin(
                [src_w, src_w, src_h, input.len()],
                [0, 0, src_w as i32 - 1, src_h as i32 - 1],
            )
            .unwrap();
        let block = window.block(&input, src_w, origin);
        assert!(admits_put_cell(&block));
        let mut cell_out = [0xa5u8; 16];
        assert!(!put_cell(token, &block, &mut cell_out, 4));
        assert_eq!(
            selected_byte_put(token, &block, 4).map(|entry| entry.id),
            Some("subpel.byte-put.strips.avx2")
        );
        let mut out = [0xa5u8; 16];
        assert!(put(token, &block, &mut out, 4));
        let expected: Vec<u8> = reference_subpel(&words, src_w, src_h, &params)
            .into_iter()
            .map(|v| u8::try_from(v).unwrap())
            .collect();
        assert_eq!(out.as_slice(), expected.as_slice());
    }
}
