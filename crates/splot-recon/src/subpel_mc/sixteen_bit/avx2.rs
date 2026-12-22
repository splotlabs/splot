// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Unscaled § 7.13.3.18 interpolation of 16-bit storage of `super` in AVX2 word lanes, on the validated rows of `rows`.

#![expect(clippy::inline_always, reason = "measured word-lane row helpers")]

use super::super::block::{Block, Sink, Taps};
use super::super::rows::{self, Average, Out, Prep, Put};
pub(super) use cells::{compound_cell, compound_windows, program};

pub(super) mod cells;
use core::arch::x86_64::*;
use core::cell::Cell;
use fearless_simd::{
    Avx2, Simd, SimdBase, SimdCombine, SimdFrom, SimdNarrow, SimdSplit, SimdWiden, i16x8, i16x16,
    i32x4, i32x8, u8x32, u16x8, u16x16,
};

pub(super) fn predict(t: Avx2, block: &Block<'_, u16>, sink: &mut Sink<'_>) {
    predict_lanes(t, block, sink);
}

macro_rules! specialize {
    ($four:expr, $pairs:expr, $f:ident($($arg:expr),*)) => {
        match ($four, $pairs) {
            (true, 1) => $f::<4, 1, _>($($arg),*),
            (true, 2) => $f::<4, 2, _>($($arg),*),
            (true, 3) => $f::<4, 3, _>($($arg),*),
            (true, _) => $f::<4, 4, _>($($arg),*),
            (false, 1) => $f::<8, 1, _>($($arg),*),
            (false, 2) => $f::<8, 2, _>($($arg),*),
            (false, 3) => $f::<8, 3, _>($($arg),*),
            (false, _) => $f::<8, 4, _>($($arg),*),
        }
    };
}

macro_rules! specialize_pairs {
    ($four:expr, $h:expr, $v:expr, $f:ident $args:tt) => {
        specialize_pairs!(@ $four, $h, $v, $f $args,
            [1 1, 1 2, 1 3, 1 4, 2 1, 2 2, 2 3, 2 4],
            [1 1, 1 2, 1 3, 1 4, 2 1, 2 2, 2 3, 2 4, 3 1, 3 2, 3 3, 3 4, 4 1, 4 2, 4 3, 4 4])
    };
    (@ $four:expr, $h:expr, $v:expr, $f:ident $args:tt, [$($h4:literal $v4:literal),*], [$($h8:literal $v8:literal),*]) => {
        match ($four, $h.min(4), $v.min(4)) {
            $((true, $h4, $v4) => $f::<4, $h4, $v4, _> $args,)*
            $((false, $h8, $v8) => $f::<8, $h8, $v8, _> $args,)*
            _ => {}
        }
    };
}

fearless_simd::kernel! {
    #[inline]
    fn predict_lanes(t: Avx2, block: &Block<'_, u16>, sink: &mut Sink<'_>) {
        let w = block.w;
        match sink {
            Sink::PutWide { output, stride, max } => { let stride = *stride; shapes(t, block, &mut Put { output, stride }, *max); }
            Sink::Prep { output, stride } => { let stride = *stride; shapes(t, block, &mut Prep { output, stride }, 0); }
            Sink::PrepNarrow { output, stride } => { let stride = *stride; shapes(t, block, &mut Prep { output, stride }, 0); }
            Sink::AverageWide { pred0, forward, output, stride, max } => {
                let (forward, stride) = (*forward, *stride);
                shapes(t, block, &mut Average { pred0, w, forward, output, stride }, *max);
            }
            Sink::AverageWideNarrow { pred0, forward, output, stride, max } => {
                let (forward, stride) = (*forward, *stride);
                shapes(t, block, &mut Average { pred0, w, forward, output, stride }, *max);
            }
            Sink::Put { .. } | Sink::Average { .. } | Sink::AverageNarrow { .. } => {}
        }
    }
}

#[inline]
#[target_feature(enable = "avx2")]
fn shapes<O: WordOut>(t: Avx2, block: &Block<'_, u16>, out: &mut O, max: u16) {
    let four = block.w == 4;
    let (h, v) = (block.horizontal.map(eighths), block.vertical.map(eighths));
    if O::PUT
        && block.w >= 16
        && block.stride > 16
        && h.is_none_or(|h| h.is_some())
        && v.is_none_or(|v| v.is_some())
    {
        let (h, v) = (h.flatten(), v.flatten());
        match (h, v) {
            (Some(h), Some(v)) => bilinear::<_, true, 1>(t, block, (h, v), out, max),
            (Some(h), None) => bilinear::<_, true, 0>(t, block, (h, (0, 0)), out, max),
            (None, Some(v)) => bilinear::<_, false, 1>(t, block, ((0, 0), v), out, max),
            (None, None) => copy(t, block, out, max),
        }
        return;
    }
    match (block.horizontal, block.vertical) {
        (Some(taps), None) => match (four, taps.count) {
            (true, 1) => horizontal::<4, 1, _>(t, block, taps, out, max),
            (true, _) => horizontal::<4, 2, _>(t, block, taps, out, max),
            (false, 1) => horizontal::<8, 1, _>(t, block, taps, out, max),
            (false, 2) => horizontal::<8, 2, _>(t, block, taps, out, max),
            (false, 3) => horizontal::<8, 3, _>(t, block, taps, out, max),
            (false, _) => horizontal::<8, 4, _>(t, block, taps, out, max),
        },
        (None, Some(taps)) => specialize!(four, taps.count, vertical(t, block, taps, out, max)),
        (Some(h_taps), Some(v_taps)) => specialize_pairs!(
            four,
            h_taps.count,
            v_taps.count,
            two_pass(t, block, (h_taps, v_taps), out, max)
        ),
        (None, None) => copy(t, block, out, max),
    }
}

trait WordOut: Out {
    const NARROW16: bool = false;
    fn first(t: Avx2, _: &Self::Row<'_>, _: Option<&Self::Row<'_>>) -> __m256i {
        i32x8::splat(t, 0).into()
    }
    fn first16(t: Avx2, _: &Self::Row<'_>) -> __m256i {
        i16x16::splat(t, 0).into()
    }
    fn words(_: Avx2, _: Self::Row<'_>, _: Option<Self::Row<'_>>, _: __m128i) {}
    fn sums(_: Avx2, _: Self::Row<'_>, _: Option<Self::Row<'_>>, _: __m256i) {}
    fn words16(_: Avx2, _: Self::Row<'_>, _: __m256i) {}
    fn sums16(_: Avx2, _: Self::Row<'_>, _: __m256i) {}
}

#[inline(always)]
pub(super) fn store_u16(t: Avx2, a: &mut [u16], b: Option<&mut [u16]>, values: __m128i) {
    super::super::rows::store_8(a, b, u16x8::<Avx2>::simd_from(t, values).to_array());
}

impl WordOut for Put<'_, u16> {
    const NARROW16: bool = true;
    #[inline(always)]
    fn words(t: Avx2, a: &mut [u16], b: Option<&mut [u16]>, values: __m128i) {
        store_u16(t, a, b, values);
    }
    #[inline(always)]
    fn words16(t: Avx2, row: &mut [u16], values: __m256i) {
        if let Some(slot) = row.first_chunk_mut::<16>() {
            u16x16::<Avx2>::simd_from(t, values).store_array(slot);
        }
    }
}

impl WordOut for Prep<'_, i32> {
    #[inline(always)]
    fn sums(t: Avx2, a: &mut [i32], b: Option<&mut [i32]>, sums: __m256i) {
        super::super::rows::store_8(a, b, i32x8::<Avx2>::simd_from(t, sums).to_array());
    }
}

impl WordOut for Prep<'_, i16> {
    const NARROW16: bool = true;
    #[inline(always)]
    fn sums(t: Avx2, a: &mut [i16], b: Option<&mut [i16]>, sums: __m256i) {
        let biased =
            i32x8::<Avx2>::simd_from(t, sums) - i32x8::splat(t, super::super::COMPOUND_BIAS_10BIT);
        let (lo, hi) = biased.split();
        let values = lo.narrow(hi);
        if let Some(b) = b {
            super::super::rows::store_pair(a, b, values.to_array());
        } else if let Some(slot) = a.first_chunk_mut::<8>() {
            values.store_array(slot);
        }
    }
    #[inline(always)]
    fn sums16(t: Avx2, row: &mut [i16], sums: __m256i) {
        if let Some(slot) = row.first_chunk_mut::<16>() {
            i16x16::<Avx2>::simd_from(t, sums).store_array(slot);
        }
    }
}

impl WordOut for Average<'_, i16, u16> {
    const NARROW16: bool = true;
    #[inline(always)]
    fn first(t: Avx2, (a, _): &(&[i16], &mut [u16]), b: Option<&(&[i16], &mut [u16])>) -> __m256i {
        let bias = i32x8::splat(t, super::super::COMPOUND_BIAS_10BIT);
        let half = |lanes: Option<&[i16; 4]>| lanes.copied().unwrap_or([0; 4]);
        let v = match b {
            Some((b, _)) => {
                let ([a0, a1, a2, a3], [b0, b1, b2, b3]) =
                    (half(a.first_chunk()), half(b.first_chunk()));
                i16x8::load_array(t, [a0, a1, a2, a3, b0, b1, b2, b3])
            }
            None => a
                .first_chunk::<8>()
                .map_or(i16x8::splat(t, 0), |l| i16x8::load_array_ref(t, l)),
        };
        let (lo, hi) = v.widen();
        (lo.combine(hi) + bias).into()
    }
    #[inline(always)]
    fn first16(t: Avx2, (a, _): &(&[i16], &mut [u16])) -> __m256i {
        a.first_chunk::<16>()
            .map_or(i16x16::splat(t, 0), |l| i16x16::load_array_ref(t, l))
            .into()
    }
    #[inline(always)]
    fn words(
        t: Avx2,
        (_, a): (&[i16], &mut [u16]),
        b: Option<(&[i16], &mut [u16])>,
        values: __m128i,
    ) {
        store_u16(t, a, b.map(|(_, b)| b), values);
    }
    #[inline(always)]
    fn words16(t: Avx2, (_, row): (&[i16], &mut [u16]), values: __m256i) {
        if let Some(slot) = row.first_chunk_mut::<16>() {
            u16x16::<Avx2>::simd_from(t, values).store_array(slot);
        }
    }
}

impl WordOut for Average<'_, i32, u16> {
    #[inline(always)]
    fn first(t: Avx2, (a, _): &(&[i32], &mut [u16]), b: Option<&(&[i32], &mut [u16])>) -> __m256i {
        let half = |lanes: Option<&[i32; 4]>| {
            lanes.map_or(i32x4::splat(t, 0), |lanes| i32x4::load_array_ref(t, lanes))
        };
        match b {
            Some((b, _)) => t
                .combine_i32x4(half(a.first_chunk()), half(b.first_chunk()))
                .into(),
            None => a
                .first_chunk::<8>()
                .map_or(i32x8::splat(t, 0), |lanes| i32x8::load_array_ref(t, lanes))
                .into(),
        }
    }
    #[inline(always)]
    fn words(
        t: Avx2,
        (_, a): (&[i32], &mut [u16]),
        b: Option<(&[i32], &mut [u16])>,
        values: __m128i,
    ) {
        store_u16(t, a, b.map(|(_, b)| b), values);
    }
}

#[inline]
#[target_feature(enable = "avx2")]
fn round<const S: i32>(x: __m256i) -> __m256i {
    _mm256_srai_epi32::<S>(_mm256_add_epi32(x, _mm256_set1_epi32(1 << S >> 1)))
}

#[inline]
#[target_feature(enable = "avx2")]
fn round_bias<const S: i32>(x: __m256i) -> __m256i {
    let off = (1 << S >> 1) - (super::super::COMPOUND_BIAS_10BIT << S);
    _mm256_srai_epi32::<S>(_mm256_add_epi32(x, _mm256_set1_epi32(off)))
}

#[inline]
#[target_feature(enable = "avx2")]
fn emit16<O: WordOut, const PUT_OFF: i32, const PUT_S: i32, const PREP_S: i32>(
    t: Avx2,
    (max, avg_wts): (__m256i, __m256i),
    row: O::Row<'_>,
    lo32: __m256i,
    hi32: __m256i,
) {
    if O::PUT {
        let put = |x: __m256i| {
            _mm256_srai_epi32::<PUT_S>(_mm256_add_epi32(x, _mm256_set1_epi32(PUT_OFF)))
        };
        O::words16(
            t,
            row,
            _mm256_min_epu16(_mm256_packus_epi32(put(lo32), put(hi32)), max),
        );
        return;
    }
    let p1 = _mm256_packs_epi32(round_bias::<PREP_S>(lo32), round_bias::<PREP_S>(hi32));
    if O::AVERAGE {
        let p0 = O::first16(t, &row);
        O::words16(t, row, blend_pair16(p0, p1, avg_wts, max));
    } else {
        O::sums16(t, row, p1);
    }
}

#[inline]
#[target_feature(enable = "avx2")]
fn blend_pair16(p0: __m256i, p1: __m256i, avg_wts: __m256i, max: __m256i) -> __m256i {
    let bias = _mm256_set1_epi32((super::super::COMPOUND_BIAS_10BIT << 4) + 128);
    let blend =
        |pair| _mm256_srai_epi32::<8>(_mm256_add_epi32(_mm256_madd_epi16(pair, avg_wts), bias));
    let (lo, hi) = (
        blend(_mm256_unpacklo_epi16(p0, p1)),
        blend(_mm256_unpackhi_epi16(p0, p1)),
    );
    _mm256_min_epu16(_mm256_packus_epi32(lo, hi), max)
}

#[inline]
#[target_feature(enable = "avx2")]
fn narrow_weights<O: WordOut>(out: &O) -> Option<__m256i> {
    if !O::NARROW16 {
        return None;
    }
    if !O::AVERAGE {
        return Some(_mm256_setzero_si256());
    }
    let f = out.forward();
    let b = i16::try_from(16 - f).ok()?;
    Some(_mm256_set1_epi32((f & 0xFFFF) | (i32::from(b) << 16)))
}

#[inline]
#[target_feature(enable = "avx2")]
fn average(first: __m256i, sums: __m256i, forward: i32) -> __m256i {
    if forward == 8 {
        return round::<5>(_mm256_add_epi32(first, sums));
    }
    let delta = _mm256_mullo_epi32(_mm256_sub_epi32(first, sums), _mm256_set1_epi32(forward));
    round::<8>(_mm256_add_epi32(_mm256_slli_epi32::<4>(sums), delta))
}

#[inline]
#[target_feature(enable = "avx2")]
fn store<O: WordOut>(
    t: Avx2,
    (forward, max): (i32, __m128i),
    (a, b): (O::Row<'_>, Option<O::Row<'_>>),
    values: __m256i,
    sums: __m256i,
) {
    let clip = |x: __m256i| {
        let words = _mm_packus_epi32(_mm256_castsi256_si128(x), _mm256_extracti128_si256::<1>(x));
        _mm_min_epu16(words, max)
    };
    if O::PUT {
        O::words(t, a, b, clip(values));
    } else if O::AVERAGE {
        let first = O::first(t, &a, b.as_ref());
        O::words(t, a, b, clip(average(first, sums, forward)));
    } else {
        O::sums(t, a, b, sums);
    }
}

#[inline]
#[target_feature(enable = "avx2")]
fn clip(out: &impl Out, max: u16) -> (i32, __m128i) {
    (out.forward(), _mm_set1_epi16(max as i16))
}

#[inline]
#[target_feature(enable = "avx2")]
fn weights(taps: &Taps) -> [__m256i; 4] {
    taps.full.map(|pair| _mm256_set1_epi32(pair))
}

macro_rules! madds {
    ($pairs:expr, $weights:expr, $pair:expr) => {{
        let (weights, pair): (&[__m256i; 4], _) = ($weights, $pair);
        let mut sum = _mm256_madd_epi16(pair(0), weights[0]);
        unroll!(p < $pairs, [1 2 3] => {
            sum = _mm256_add_epi32(sum, _mm256_madd_epi16(pair(p), weights[p]));
        });
        sum
    }};
}
pub(super) use madds;

#[inline]
#[target_feature(enable = "avx2")]
fn load8(t: Avx2, row: &[u16], k: usize) -> Option<__m128i> {
    Some(u16x8::load_array_ref(t, row.get(k..)?.first_chunk::<8>()?).into())
}

#[inline]
#[target_feature(enable = "avx2")]
fn load2x8(t: Avx2, row: &[u16], j: usize, k: usize) -> Option<__m256i> {
    Some(_mm256_set_m128i(load8(t, row, k)?, load8(t, row, j)?))
}

#[inline]
#[target_feature(enable = "avx2")]
fn row_sums<const P: usize>(t: Avx2, row: &[u16], weights: &[__m256i; 4]) -> Option<__m256i> {
    if P > 1 {
        let row = row.first_chunk::<16>()?;
        let (low, one, high) = (load8(t, row, 0)?, load8(t, row, 1)?, load8(t, row, 8)?);
        return Some(sums_of::<P>((low, one, high), weights));
    }
    let low = load2x8(t, row.first_chunk::<9>()?, 0, 1)?;
    Some(madds!(P, weights, |_| low))
}

#[inline]
#[target_feature(enable = "avx2")]
pub(super) fn sums_of<const P: usize>(
    (at0, at1, at8): (__m128i, __m128i, __m128i),
    weights: &[__m256i; 4],
) -> __m256i {
    let low = _mm256_set_m128i(at1, at0);
    let high = _mm256_set_m128i(_mm_srli_si128::<2>(at8), at8);
    madds!(P, weights, |p| match p {
        0 => low,
        1 => _mm256_alignr_epi8::<4>(high, low),
        2 => _mm256_alignr_epi8::<8>(high, low),
        _ => _mm256_alignr_epi8::<12>(high, low),
    })
}

#[inline]
#[target_feature(enable = "avx2")]
fn row_sums16<const P: usize>(
    t: Avx2,
    row: &[u16],
    weights: &[__m256i; 4],
) -> Option<(__m256i, __m256i)> {
    let (a0, a8) = (load8(t, row, 0)?, load8(t, row, 8)?);
    let v0 = _mm256_set_m128i(a8, a0);
    if P == 1 {
        let v1 = _mm256_set_m128i(load8(t, row, 9)?, load8(t, row, 1)?);
        return Some((
            _mm256_madd_epi16(_mm256_unpacklo_epi16(v0, v1), weights[0]),
            _mm256_madd_epi16(_mm256_unpackhi_epi16(v0, v1), weights[0]),
        ));
    }
    let row = row.first_chunk::<24>()?;
    let a16 = load8(t, row, 16)?;
    let v8 = _mm256_set_m128i(a16, a8);
    let v1 = _mm256_alignr_epi8::<2>(v8, v0);
    let v9 = _mm256_set_m128i(_mm_srli_si128::<2>(a16), _mm_alignr_epi8::<2>(a16, a8));
    let slide = |lo: __m256i, hi: __m256i, p: usize| match p {
        0 => lo,
        1 => _mm256_alignr_epi8::<4>(hi, lo),
        2 => _mm256_alignr_epi8::<8>(hi, lo),
        _ => _mm256_alignr_epi8::<12>(hi, lo),
    };
    let even = madds!(P, weights, |p| slide(v0, v8, p));
    let odd = madds!(P, weights, |p| slide(v1, v9, p));
    Some((
        _mm256_unpacklo_epi32(even, odd),
        _mm256_unpackhi_epi32(even, odd),
    ))
}

const WORD_PAIRS: [[u8; 32]; 2] = {
    let mut out = [[0; 32]; 2];
    let mut pair = 0;
    while pair < 2 {
        let mut byte = 0;
        while byte < 32 {
            let lane = byte % 16;
            let word = lane / 4 + 2 * pair + (lane / 2) % 2;
            out[pair][byte] = (2 * word + lane % 2) as u8;
            byte += 1;
        }
        pair += 1;
    }
    out
};

#[inline]
#[target_feature(enable = "avx2")]
fn pair_sums<const P: usize>(
    t: Avx2,
    (a, b): (&[u16], &[u16]),
    weights: &[__m256i; 4],
) -> Option<__m256i> {
    let low = _mm256_set_m128i(load8(t, b, 0)?, load8(t, a, 0)?);
    Some(pairs_of::<P>(t, (low, low), weights))
}

#[inline]
#[target_feature(enable = "avx2")]
fn pairs_of<const P: usize>(
    t: Avx2,
    (low, high): (__m256i, __m256i),
    weights: &[__m256i; 4],
) -> __m256i {
    let pattern = |p: usize| -> __m256i { u8x32::load_array_ref(t, &WORD_PAIRS[p % 2]).into() };
    madds!(P, weights, |p| {
        _mm256_shuffle_epi8(if p < 2 { low } else { high }, pattern(p))
    })
}

#[inline]
#[target_feature(enable = "avx2")]
fn widen8(t: Avx2, row: &[u16]) -> Option<__m256i> {
    Some(_mm256_cvtepu16_epi32(load8(t, row, 0)?))
}

#[inline]
#[target_feature(enable = "avx2")]
fn widen4(t: Avx2, a: &[u16], b: &[u16]) -> Option<__m256i> {
    let rows = _mm_unpacklo_epi64(load8(t, a, 0)?, load8(t, b, 0)?);
    Some(_mm256_cvtepu16_epi32(rows))
}

#[inline]
#[target_feature(enable = "avx2")]
fn pair(previous: __m256i, next: __m256i) -> __m256i {
    _mm256_blend_epi16::<0b1010_1010>(previous, _mm256_slli_epi32::<16>(next))
}

#[inline]
#[target_feature(enable = "avx2")]
fn strip_line(last: &Cell<__m256i>, row: Option<__m256i>) -> Option<__m256i> {
    let row = row?;
    let paired = pair(last.get(), row);
    last.set(row);
    Some(paired)
}

#[inline]
#[target_feature(enable = "avx2")]
fn pair_line(last: &Cell<__m256i>, rows: Option<__m256i>) -> Option<__m256i> {
    let rows = rows?;
    let previous = last.get();
    last.set(rows);
    Some(pair(
        previous,
        _mm256_permute2x128_si256::<0x21>(previous, rows),
    ))
}

#[inline]
#[target_feature(enable = "avx2")]
fn ring_pair<const V: usize>(
    phase: usize,
    ring: &[__m256i; 8],
    next: __m256i,
    p: usize,
) -> __m256i {
    if p + 1 < V {
        ring[(phase + 2 * p + 1) % (2 * V)]
    } else {
        next
    }
}

#[inline]
#[target_feature(enable = "avx2")]
fn pairs_pair<const V: usize>(ring: &[__m256i; 4], next: __m256i, p: usize) -> __m256i {
    if p + 1 < V { ring[p + 1] } else { next }
}

#[inline]
#[target_feature(enable = "avx2")]
pub(super) fn interleave(x: __m256i) -> __m256i {
    _mm256_permutevar8x32_epi32(x, _mm256_setr_epi32(0, 4, 1, 5, 2, 6, 3, 7))
}

#[inline]
#[target_feature(enable = "avx2")]
fn ring_tap16<const V: usize>(
    phase: usize,
    ring: &[__m256i; 8],
    next: __m256i,
    k: usize,
) -> __m256i {
    if k + 1 < 2 * V {
        ring[(phase + k) % (2 * V)]
    } else {
        next
    }
}

pub(super) fn eighths(taps: &Taps) -> Option<(i16, i16)> {
    let (first, second) = (taps.full[0] as i16, (taps.full[0] >> 16) as i16);
    let bilinear = taps.count == 1 && first > 0 && second > 0 && first + second == 128;
    (bilinear && first % 8 == 0 && second % 8 == 0).then_some((first / 8, second / 8))
}

#[inline(never)]
#[target_feature(enable = "avx2")]
fn bilinear<O: WordOut, const H: bool, const V: usize>(
    t: Avx2,
    block: &Block<'_, u16>,
    (across, down): ((i16, i16), (i16, i16)),
    out: &mut O,
    max: u16,
) {
    let max = _mm256_set1_epi16(max as i16);
    let (h0, h1) = (_mm256_set1_epi16(across.0), _mm256_set1_epi16(across.1));
    let (v0, v1) = (_mm256_set1_epi16(down.0), _mm256_set1_epi16(down.1));
    let scaled = _mm256_set1_epi16(down.0 << 11);
    let load = |row: &[u16], k: usize| -> Option<__m256i> {
        Some(u16x16::load_array_ref(t, row.get(k..)?.first_chunk::<16>()?).into())
    };
    let line = |row: &[u16]| {
        let first = load(row, 0)?;
        if !H {
            return Some(first);
        }
        let second = load(row, 1)?;
        Some(_mm256_add_epi16(
            _mm256_mullo_epi16(first, h0),
            _mm256_mullo_epi16(second, h1),
        ))
    };
    let vertical = |phase: usize, ring: &[__m256i; 8], next: __m256i| {
        if V == 0 {
            return next;
        }
        let previous = ring[phase % 2];
        if !H {
            return _mm256_add_epi16(
                _mm256_mullo_epi16(previous, v0),
                _mm256_mullo_epi16(next, v1),
            );
        }
        let delta = _mm256_sub_epi16(previous, next);
        let near = _mm256_add_epi16(next, _mm256_mulhrs_epi16(delta, scaled));
        let low = _mm256_and_si256(
            _mm256_srli_epi16::<3>(_mm256_mullo_epi16(delta, v0)),
            _mm256_set1_epi16(1),
        );
        _mm256_sub_epi16(near, low)
    };
    let emit = |row: O::Row<'_>, y: __m256i| {
        let put = _mm256_srli_epi16::<4>(_mm256_add_epi16(y, _mm256_set1_epi16(8)));
        O::words16(t, row, _mm256_min_epu16(put, max));
    };
    let zero = _mm256_setzero_si256();
    let reach = if H { 17 } else { 16 };
    rows::strips::<u16, _, _, O, V>(block, out, (16, reach), zero, line, vertical, emit);
}

#[inline(never)]
#[target_feature(enable = "avx2")]
fn copy<O: WordOut>(t: Avx2, block: &Block<'_, u16>, out: &mut O, max: u16) {
    let zero = _mm256_setzero_si256();
    if block.w >= 16
        && block.stride >= 16
        && let Some(avg_wts) = narrow_weights(out)
    {
        let max256 = _mm256_set1_epi16(max as i16);
        let bias = _mm256_set1_epi16(super::super::COMPOUND_BIAS_10BIT as i16);
        let line = |row: &[u16]| Some(u16x16::load_array_ref(t, row.first_chunk::<16>()?).into());
        let emit = |row: O::Row<'_>, v: __m256i| {
            if O::PUT {
                O::words16(t, row, _mm256_min_epu16(v, max256));
                return;
            }
            let p1 = _mm256_sub_epi16(_mm256_slli_epi16::<4>(v), bias);
            if O::AVERAGE {
                let p0 = O::first16(t, &row);
                O::words16(t, row, blend_pair16(p0, p1, avg_wts, max256));
            } else {
                O::sums16(t, row, p1);
            }
        };
        rows::strips::<u16, _, _, O, 0>(block, out, (16, 16), zero, line, |_, _, next| next, emit);
        return;
    }
    let clip = clip(out, max);
    if block.w == 4 {
        let emit = |a: O::Row<'_>, b: O::Row<'_>, x: __m256i| {
            store::<O>(t, clip, (a, Some(b)), x, _mm256_slli_epi32::<4>(x));
        };
        let line = |a: &[u16], b: &[u16]| widen4(t, a, b);
        rows::pairs::<u16, _, _, O, 0>(block, out, 8, zero, line, |_, next| next, emit);
        return;
    }
    let emit = |r: O::Row<'_>, x: __m256i| {
        store::<O>(t, clip, (r, None), x, _mm256_slli_epi32::<4>(x));
    };
    let line = |row: &[u16]| widen8(t, row);
    rows::strips::<u16, _, _, O, 0>(block, out, (8, 8), zero, line, |_, _, next| next, emit);
}

#[inline(never)]
#[target_feature(enable = "avx2")]
fn horizontal<const W: usize, const P: usize, O: WordOut>(
    t: Avx2,
    block: &Block<'_, u16>,
    taps: &Taps,
    out: &mut O,
    max: u16,
) {
    let weights = weights(taps);
    let zero = _mm256_setzero_si256();
    let reach16 = if P == 1 { 17 } else { 24 };
    if max <= 1023
        && W >= 8
        && block.w >= 16
        && block.stride >= reach16
        && let Some(avg_wts) = narrow_weights(out)
    {
        let cfg = (_mm256_set1_epi16(max as i16), avg_wts);
        let line = |row: &[u16]| row_sums16::<P>(t, row, &weights);
        let emit = |r: O::Row<'_>, (lo, hi): (__m256i, __m256i)| {
            emit16::<O, 68, 7, 3>(t, cfg, r, lo, hi);
        };
        rows::strips::<u16, _, _, O, 0>(
            block,
            out,
            (16, reach16),
            (zero, zero),
            line,
            |_, _, next| next,
            emit,
        );
        return;
    }
    let clip = clip(out, max);
    let put = |x: __m256i| _mm256_srai_epi32::<7>(_mm256_add_epi32(x, _mm256_set1_epi32(68)));
    if W == 4 {
        let line = |a: &[u16], b: &[u16]| pair_sums::<P>(t, (a, b), &weights);
        let emit = |a: O::Row<'_>, b: O::Row<'_>, x: __m256i| {
            store::<O>(t, clip, (a, Some(b)), put(x), round::<3>(x));
        };
        let reach = if P > 2 { 12 } else { 8 };
        rows::pairs::<u16, _, _, O, 0>(block, out, reach, zero, line, |_, next| next, emit);
        return;
    }
    let line = |row: &[u16]| row_sums::<P>(t, row, &weights);
    let emit = |r: O::Row<'_>, x: __m256i| {
        let x = interleave(x);
        store::<O>(t, clip, (r, None), put(x), round::<3>(x));
    };
    let reach = if P > 1 { 16 } else { 9 };
    rows::strips::<u16, _, _, O, 0>(block, out, (8, reach), zero, line, |_, _, next| next, emit);
}

#[inline(never)]
#[target_feature(enable = "avx2")]
fn vertical<const W: usize, const P: usize, O: WordOut>(
    t: Avx2,
    block: &Block<'_, u16>,
    taps: &Taps,
    out: &mut O,
    max: u16,
) {
    let weights = weights(taps);
    let zero = _mm256_setzero_si256();
    if W >= 8
        && block.w >= 16
        && block.stride >= 16
        && let Some(avg_wts) = narrow_weights(out)
    {
        let cfg = (_mm256_set1_epi16(max as i16), avg_wts);
        let line = |row: &[u16]| Some(u16x16::load_array_ref(t, row.first_chunk::<16>()?).into());
        let vertical = |phase, ring: &[__m256i; 8], next| {
            let tap = |k: usize| ring_tap16::<P>(phase, ring, next, k);
            (
                madds!(P, &weights, |p| _mm256_unpacklo_epi16(
                    tap(2 * p),
                    tap(2 * p + 1)
                )),
                madds!(P, &weights, |p| _mm256_unpackhi_epi16(
                    tap(2 * p),
                    tap(2 * p + 1)
                )),
            )
        };
        let emit = |r: O::Row<'_>, (lo, hi): (__m256i, __m256i)| {
            emit16::<O, 64, 7, 3>(t, cfg, r, lo, hi);
        };
        rows::strips::<u16, _, _, O, P>(block, out, (16, 16), zero, line, vertical, emit);
        return;
    }
    let clip = clip(out, max);
    let last = Cell::new(zero);
    if W == 4 {
        let line = |a: &[u16], b: &[u16]| pair_line(&last, widen4(t, a, b));
        let vertical =
            |ring: &[__m256i; 4], next| madds!(P, &weights, |p| pairs_pair::<P>(ring, next, p));
        let emit = |a: O::Row<'_>, b: O::Row<'_>, y: __m256i| {
            store::<O>(t, clip, (a, Some(b)), round::<7>(y), round::<3>(y));
        };
        rows::pairs::<u16, _, _, O, P>(block, out, 8, zero, line, vertical, emit);
        return;
    }
    let line = |row: &[u16]| strip_line(&last, widen8(t, row));
    let vertical = |phase, ring: &[__m256i; 8], next| {
        madds!(P, &weights, |p| ring_pair::<P>(phase, ring, next, p))
    };
    let emit = |r: O::Row<'_>, y: __m256i| {
        store::<O>(t, clip, (r, None), round::<7>(y), round::<3>(y));
    };
    rows::strips::<u16, _, _, O, P>(block, out, (8, 8), zero, line, vertical, emit);
}

#[inline(never)]
#[target_feature(enable = "avx2")]
fn two_pass<const W: usize, const H: usize, const V: usize, O: WordOut>(
    t: Avx2,
    block: &Block<'_, u16>,
    (h_taps, v_taps): (&Taps, &Taps),
    out: &mut O,
    max: u16,
) {
    let (h_weights, v_weights) = (weights(h_taps), weights(v_taps));
    let zero = _mm256_setzero_si256();
    let reach16 = if H == 1 { 17 } else { 24 };
    if max <= 1023
        && W >= 8
        && block.w >= 16
        && block.stride >= reach16
        && let Some(avg_wts) = narrow_weights(out)
    {
        let cfg = (_mm256_set1_epi16(max as i16), avg_wts);
        let line = |row: &[u16]| {
            let (lo, hi) = row_sums16::<H>(t, row, &h_weights)?;
            Some(_mm256_packs_epi32(round::<3>(lo), round::<3>(hi)))
        };
        let vertical = |phase, ring: &[__m256i; 8], next| {
            let tap = |k: usize| ring_tap16::<V>(phase, ring, next, k);
            (
                madds!(V, &v_weights, |p| _mm256_unpacklo_epi16(
                    tap(2 * p),
                    tap(2 * p + 1)
                )),
                madds!(V, &v_weights, |p| _mm256_unpackhi_epi16(
                    tap(2 * p),
                    tap(2 * p + 1)
                )),
            )
        };
        let emit = |r: O::Row<'_>, (lo, hi): (__m256i, __m256i)| {
            emit16::<O, 1024, 11, 7>(t, cfg, r, lo, hi);
        };
        rows::strips::<u16, _, _, O, V>(block, out, (16, reach16), zero, line, vertical, emit);
        return;
    }
    let clip = clip(out, max);
    let last = Cell::new(zero);
    if W == 4 {
        let line = |a: &[u16], b: &[u16]| {
            let sums = pair_sums::<H>(t, (a, b), &h_weights).map(|x| round::<3>(x));
            pair_line(&last, sums)
        };
        let vertical =
            |ring: &[__m256i; 4], next| madds!(V, &v_weights, |p| pairs_pair::<V>(ring, next, p));
        let emit = |a: O::Row<'_>, b: O::Row<'_>, y: __m256i| {
            store::<O>(t, clip, (a, Some(b)), round::<11>(y), round::<7>(y));
        };
        let reach = if H > 2 { 12 } else { 8 };
        rows::pairs::<u16, _, _, O, V>(block, out, reach, zero, line, vertical, emit);
        return;
    }
    let line = |row: &[u16]| {
        strip_line(
            &last,
            row_sums::<H>(t, row, &h_weights).map(|x| round::<3>(x)),
        )
    };
    let vertical = |phase, ring: &[__m256i; 8], next| {
        madds!(V, &v_weights, |p| ring_pair::<V>(phase, ring, next, p))
    };
    let emit = |r: O::Row<'_>, y: __m256i| {
        let y = interleave(y);
        store::<O>(t, clip, (r, None), round::<11>(y), round::<7>(y));
    };
    let reach = if H > 1 { 16 } else { 9 };
    rows::strips::<u16, _, _, O, V>(block, out, (8, reach), zero, line, vertical, emit);
}
