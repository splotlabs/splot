// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The eight-bit unscaled § 7.13.3.18 interpolation of `super` in AVX2 lanes.

use super::super::block::{Block, Sink, Taps};
use super::super::rows::{self, Average, Out, Prep, Put, by_taps, drive_v, with_avx2_stage};
use super::pairs;
use core::arch::x86_64::*;
use fearless_simd::{Avx2, SimdBase, SimdFrom, i16x8, i16x16, u8x16, u8x32};

pub(in crate::subpel_mc) fn fits<T>(block: &Block<'_, T>) -> bool {
    block.w >= 16 || (block.h.is_multiple_of(2) && (block.w == 4 || block.w >= 8))
}

pub(super) fn predict(t: Avx2, block: &Block<'_, u8>, sink: &mut Sink<'_>) -> bool {
    fits(block).then(|| predict_on(t, block, sink)).is_some()
}

#[inline]
fn admits_put_cell(b: &Block<'_, u8>) -> bool {
    let ok = (b.horizontal.is_some() || b.vertical.is_some())
        && (b.w != 4 || b.horizontal.is_none_or(|t| t.count <= 2));
    b.h == b.w && matches!(b.w, 4 | 8) && ok
}

macro_rules! declare_byte_put {
    ($($variant:literal => { id: $id:literal, isa: $isa:literal, features: [$($f:literal),+ $(,)?], constraints: $c:literal, admits: $admits:expr, call: $call:expr $(,)? }),+ $(,)?) => {
        pub(in crate::subpel_mc) fn put(t: Avx2, block: &Block<'_, u8>, output: &mut [u8], stride: usize) -> bool {
            $(if ($admits)(block) && ($call)(t, block, output, stride) { return true; })+
            false
        }
        #[cfg(test)]
        pub(in crate::subpel_mc) const BYTE_PUT_KERNELS: &[tests::BytePutEntry] = &[$(tests::BytePutEntry { variant: $variant, id: $id, isa: $isa, admits: $admits, call: $call }),+];
    };
}

declare_byte_put! {
    "cell" => { id: "subpel.byte-put.cell.avx2", isa: "avx2", features: ["avx2"], constraints: "4x4|8x8 filtered; w=4 requires h_taps<=2; cell may decline", admits: admits_put_cell, call: |t, b, o, s| cell::put(t, b, b.w, o, s) },
    "strips" => { id: "subpel.byte-put.strips.avx2", isa: "avx2", features: ["avx2"], constraints: "w>=16 or (even h and (w==4 or w>=8))", admits: fits, call: |t, b, o, s| { put_on(t, b, o, s); true } },
}

#[cfg(test)]
pub(in crate::subpel_mc) use tests::selected_byte_put;

pub(super) fn put_pair(
    t: Avx2,
    blocks: [&Block<'_, u8>; 2],
    outputs: [(&mut [u8], usize); 2],
) -> bool {
    blocks
        .into_iter()
        .zip(outputs)
        .all(|(b, (o, s))| put(t, b, o, s))
}

pub(super) fn compound_cell<const P: usize>(
    t: Avx2,
    pairs: [[&Block<'_, u8>; 2]; P],
    forward: i32,
    outputs: [(&mut [u8], usize); P],
) -> bool {
    pairs.into_iter().zip(outputs).all(|(bs, (o, s))| {
        cell::compound(t, bs, bs[0].w, forward, &mut *o, s)
            || compound_fullpel(t, bs, forward, o, s)
    })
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
    let still = blocks
        .iter()
        .all(|b| b.horizontal.is_none() && b.vertical.is_none());
    if still && (0..=16).contains(&forward) && blocks[0].w >= 16 {
        if blocks[0].w < 32 {
            still_average16(t, blocks, forward, output, stride);
        } else {
            still_average32(t, blocks, forward, output, stride);
        }
        return true;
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
    pairs
        .into_iter()
        .zip(outputs)
        .all(|(bs, (o, s))| compound_fullpel(t, bs, forward, o, s))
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

pub(super) const LANE_SHUFFLES: [[u8; 32]; 4] = pair_shuffles(false);
const HALF_SHUFFLES: [[u8; 32]; 4] = pair_shuffles(true);

pub(in crate::subpel_mc) mod cell;

fearless_simd::kernel! {
    #[inline]
    pub(in crate::subpel_mc) fn predict_on(t: Avx2, block: &Block<'_, u8>, sink: &mut Sink<'_>) {
        with_byte_sink!(sink, block.w, |out| strips(t, block, out));
    }
}

fearless_simd::kernel! {
    #[inline]
    fn put_on(t: Avx2, block: &Block<'_, u8>, output: &mut [u8], stride: usize) {
        strips(t, block, &mut Put { output, stride });
    }
}

fearless_simd::kernel! {
    #[inline]
    pub(in crate::subpel_mc) fn compound_on(t: Avx2, blocks: [&Block<'_, u8>; 2], forward: i32, pred0: &mut [i16], output: &mut [u8], stride: usize) {
        let w = blocks[0].w;
        let Some(pred0) = pred0.get_mut(..w * blocks[0].h) else { return };
        strips(t, blocks[0], &mut Prep { output: &mut *pred0, stride: w });
        strips(t, blocks[1], &mut Average { pred0, w, forward, output, stride });
    }
}

macro_rules! still_average {
    ($name:ident, $n:literal, $lanes:ident, $mean:ident, $unp_lo:ident, $unp_hi:ident, $madd:ident, $mulhrs:ident, $pack:ident, $set1:ident) => {
        fearless_simd::kernel! {
            #[inline]
            fn $name(t: Avx2, blocks: [&Block<'_, u8>; 2], forward: i32, output: &mut [u8], stride: usize) {
                let (w, h) = (blocks[0].w, blocks[0].h);
                macro_rules! loop_rows { ($op:expr) => {
                    for col in (0..w).step_by($n).map(|col| col.min(w - $n)) {
                        let [first, second] = blocks.map(|b| rows::rows(b.source, b.origin + col, rows::span(b.stride, h)?, $n));
                        let targets = rows::rows_mut(output, col, stride, $n, h);
                        let (Some((a, la)), Some((b, lb)), Some((targets, lt))) = (first, second, targets) else { return };
                        let apply = |a: &[u8], b: &[u8], target: &mut [u8]| {
                            if let (Some(a), Some(b), Some(slot)) = (a.first_chunk::<$n>(), b.first_chunk::<$n>(), target.first_chunk_mut::<$n>()) {
                                let [a, b] = [a, b].map(|row| $lanes::load_array_ref(t, row).into());
                                $lanes::<Avx2>::simd_from(t, $op(a, b)).store_array(slot);
                            }
                        };
                        for ((a, b), target) in a.zip(b).zip(targets) { apply(a, b, target); }
                        apply(la, lb, lt);
                    }
                }; }
                if forward == 8 { loop_rows!(|a, b| $mean(a, b)); }
                else {
                    let (wt, round) = ($set1(((16 - forward) << 8 | forward) as i16), $set1(1 << 11));
                    loop_rows!(|a, b| $pack($mulhrs($madd($unp_lo(a, b), wt), round), $mulhrs($madd($unp_hi(a, b), wt), round)));
                }
            }
        }
    };
}

still_average! { still_average16, 16, u8x16, _mm_avg_epu8, _mm_unpacklo_epi8, _mm_unpackhi_epi8, _mm_maddubs_epi16, _mm_mulhrs_epi16, _mm_packus_epi16, _mm_set1_epi16 }
still_average! { still_average32, 32, u8x32, _mm256_avg_epu8, _mm256_unpacklo_epi8, _mm256_unpackhi_epi8, _mm256_maddubs_epi16, _mm256_mulhrs_epi16, _mm256_packus_epi16, _mm256_set1_epi16 }

#[inline]
#[target_feature(enable = "avx2")]
fn strips<O: LaneOut>(t: Avx2, block: &Block<'_, u8>, out: &mut O) {
    let (hc, vc) = (pairs(block.horizontal), pairs(block.vertical));
    match block.w {
        4 if hc <= 2 => pair_block::<4, O>(t, block, (hc, vc), out),
        4 => {}
        w if w < 16 => {
            let last = w - 8;
            for col in (0..=last).step_by(last.max(1)) {
                let part = Block {
                    origin: block.origin + col,
                    w: 8,
                    ..*block
                };
                pair_block::<8, Cols<'_, O>>(t, &part, (hc, vc), &mut Cols(out, col));
            }
        }
        _ => strip_block::<O>(t, block, (hc, vc), out),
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
    #[inline]
    fn forward(&self) -> i32 {
        self.0.forward()
    }
    #[inline]
    fn rows(&mut self, _: usize, _: usize, n: usize) -> Option<(Self::Rows<'_>, Self::Row<'_>)> {
        self.0.rows(self.1, 8, n)
    }
}

impl<O: LaneOut> LaneOut for Cols<'_, O> {
    #[inline]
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
fn h_stage_16<const H: usize>(
    t: Avx2,
    src: &[u8],
    st: usize,
    filter: &Horizontal,
    dst: &mut [__m256i],
) -> bool {
    let Some((last_slot, slots)) = dst.split_last_mut() else {
        return false;
    };
    let span = slots.len() * st;
    let Some((body, last)) = (st >= 24)
        .then(|| src.get(..span + 24)?.split_at_checked(span))
        .flatten()
    else {
        return false;
    };
    let eval = |row: &[u8]| -> Option<__m256i> {
        let lo = load16(t, row.first_chunk::<16>()?);
        let hi = load16(t, row.get(8..)?.first_chunk::<16>()?);
        Some(horizontal_value::<1>(
            false,
            filter.sums::<H>(_mm256_set_m128i(hi, lo)),
        ))
    };
    for (row, slot) in body.chunks_exact(st).zip(slots) {
        let Some(v) = eval(row) else { return false };
        *slot = v;
    }
    let Some(v) = eval(last) else { return false };
    *last_slot = v;
    true
}

#[inline(never)]
#[target_feature(enable = "avx2")]
fn v_stage_16<O: LaneOut, const V: usize>(
    t: Avx2,
    stage: &[__m256i],
    words: &[__m256i; 4],
    span: (usize, usize),
    out: &mut O,
) {
    let (forward, zero) = (out.forward(), _mm256_setzero_si256());
    drive_v::<O, 16, 8>(
        stage,
        2 * V - 1,
        span,
        out,
        [zero; 8],
        |ring, row, next, shift| {
            let vals =
                word_value::<1, V>(
                    O::PUT,
                    words,
                    |k| if k + 1 < 2 * V { ring[k] } else { next },
                );
            store16(t, O::row(row), vals, forward);
            if shift {
                *ring = [
                    ring[1], ring[2], ring[3], ring[4], ring[5], ring[6], ring[7], zero,
                ];
                ring[2 * V - 2] = next;
            }
        },
    );
}

#[inline(never)]
#[target_feature(enable = "avx2")]
fn strip_block<O: LaneOut>(t: Avx2, block: &Block<'_, u8>, (hc, vc): (usize, usize), out: &mut O) {
    let (put, forward, zero) = (O::PUT, out.forward(), _mm256_setzero_si256());
    let emit = |row: O::Row<'_>, values: __m256i| store16(t, O::row(row), values, forward);
    if hc > 0 && vc > 0 {
        let words = weights::<4>(block.vertical).1;
        let filter = by_taps!(hc, |H| Horizontal::new::<16, H>(
            t,
            block.horizontal.unwrap_or(&SKIPPED)
        ));
        let (bw, bh, st) = (block.w, block.h, block.stride);
        with_avx2_stage(bh + 2 * vc - 1, |stg| {
            for col in (0..bw).step_by(16).map(|c| c.min(bw - 16)) {
                let Some(src) = block.source.get(block.origin + col..) else {
                    return;
                };
                if !by_taps!(hc, |H| h_stage_16::<H>(t, src, st, &filter, stg)) {
                    return;
                }
                by_taps!(vc, |V| v_stage_16::<O, V>(t, stg, &words, (col, bh), out));
            }
        });
        return;
    }
    if vc == 0 {
        if hc == 0 {
            let line = |row: &[u8]| Some(_mm256_cvtepu8_epi16(load16(t, row.first_chunk::<16>()?)));
            let vert = |_: usize, _: &[__m256i; 8], next| {
                if put {
                    next
                } else {
                    _mm256_slli_epi16::<4>(next)
                }
            };
            rows::strips::<u8, _, _, O, 0>(block, out, (16, 16), zero, line, vert, emit);
            return;
        }
        by_taps!(hc, |H| {
            let filter = Horizontal::new::<16, H>(t, block.horizontal.unwrap_or(&SKIPPED));
            let line = |row: &[u8]| {
                let lo = load16(t, row.first_chunk::<16>()?);
                let hi = load16(t, row.get(8..)?.first_chunk::<16>()?);
                Some(horizontal_value::<0>(
                    put,
                    filter.sums::<H>(_mm256_set_m128i(hi, lo)),
                ))
            };
            rows::strips::<u8, _, _, O, 0>(block, out, (16, 24), zero, line, |_, _, x| x, emit);
        });
        return;
    }
    by_taps!(vc, |V| {
        let (bytes, _) = weights::<V>(block.vertical);
        let line = |row: &[u8]| {
            let low = load16(t, row.first_chunk::<16>()?);
            Some(_mm256_permute4x64_epi64::<0b01_01_00_00>(
                _mm256_castsi128_si256(low),
            ))
        };
        let vert = |ph: usize, ring: &[__m256i; 8], next| {
            byte_value::<V>(put, &bytes, |k| {
                if k + 1 < 2 * V {
                    ring[(ph + k) % (2 * V)]
                } else {
                    next
                }
            })
        };
        rows::strips::<u8, _, _, O, V>(block, out, (16, 16), zero, line, vert, emit);
    });
}

#[inline]
#[target_feature(enable = "avx2")]
fn load_pair<const C: usize>(t: Avx2, a: &[u8], b: &[u8]) -> Option<__m256i> {
    if C == 8 {
        Some(_mm256_set_m128i(
            load16(t, b.first_chunk::<16>()?),
            load16(t, a.first_chunk::<16>()?),
        ))
    } else {
        let w8 = |r: &[u8]| Some(i64::from_le_bytes(*r.first_chunk::<8>()?));
        Some(_mm256_castsi128_si256(_mm_set_epi64x(w8(b)?, w8(a)?)))
    }
}

#[inline]
#[target_feature(enable = "avx2")]
fn pair_tap<const C: usize, const V: usize>(
    ring: &[__m256i; 4],
    next: __m256i,
    k: usize,
) -> __m256i {
    let pair = |i: usize| if i < V { ring[i] } else { next };
    if k.is_multiple_of(2) {
        pair(k / 2)
    } else if C == 8 {
        _mm256_permute2x128_si256::<0x21>(pair(k / 2), pair(k / 2 + 1))
    } else {
        _mm256_alignr_epi8::<8>(pair(k / 2 + 1), pair(k / 2))
    }
}

#[inline]
#[target_feature(enable = "avx2")]
fn store_pair<const C: usize>(t: Avx2, a: Row<'_>, b: Row<'_>, values: __m256i, forward: i32) {
    let (low, high) = (
        _mm256_castsi256_si128(values),
        _mm256_extracti128_si256::<1>(values),
    );
    match (a, b) {
        (Row::Bytes(a), Row::Bytes(b)) => bytes_pair::<C>(a, b, values),
        (Row::Narrow(a), Row::Narrow(b)) if C == 8 => {
            for (row, lanes) in [(a, low), (b, high)] {
                if let Some(slot) = row.first_chunk_mut::<8>() {
                    i16x8::<Avx2>::simd_from(t, lanes).store_array(slot);
                }
            }
        }
        (Row::Narrow(a), Row::Narrow(b)) => {
            rows::store_pair(a, b, i16x8::<Avx2>::simd_from(t, low).to_array());
        }
        (Row::AverageNarrow(fa, a), Row::AverageNarrow(fb, b)) => {
            let first = if C == 8 {
                let l = |r: &[i16]| {
                    r.first_chunk::<8>()
                        .map_or(_mm_setzero_si128(), |x| i16x8::load_array_ref(t, x).into())
                };
                _mm256_set_m128i(l(fb), l(fa))
            } else {
                let w = |r: &[i16]| {
                    r.first_chunk::<4>().map_or(0, |x| {
                        x.iter()
                            .rev()
                            .fold(0i64, |acc, &v| acc << 16 | i64::from(v as u16))
                    })
                };
                _mm256_castsi128_si256(_mm_set_epi64x(w(fb), w(fa)))
            };
            bytes_pair::<C>(a, b, average(first, values, forward));
        }
        _ => {}
    }
}

#[inline(never)]
#[target_feature(enable = "avx2")]
fn h_stage_pair<const C: usize, const H: usize>(
    t: Avx2,
    block: &Block<'_, u8>,
    filter: &Horizontal,
    dst: &mut [__m256i],
) -> bool {
    let st = block.stride;
    let Some(span) = (st >= 2 * C && !dst.is_empty())
        .then(|| rows::span(2 * st, dst.len()))
        .flatten()
    else {
        return false;
    };
    let (Some((source, last)), Some((last_slot, slots))) = (
        rows::rows(block.source, block.origin, span, 2 * C),
        dst.split_last_mut(),
    ) else {
        return false;
    };
    for (pair_row, slot) in source.zip(slots) {
        let Some(raw) = pair_row
            .get(st..)
            .and_then(|b| load_pair::<C>(t, pair_row, b))
        else {
            return false;
        };
        *slot = horizontal_value::<1>(false, filter.sums::<H>(raw));
    }
    let Some(raw) = load_pair::<C>(t, last, last) else {
        return false;
    };
    *last_slot = horizontal_value::<1>(false, filter.sums::<H>(raw));
    true
}

#[inline(never)]
#[target_feature(enable = "avx2")]
fn v_stage_pair<const C: usize, O: LaneOut, const V: usize>(
    t: Avx2,
    stage: &[__m256i],
    words: &[__m256i; 4],
    bh: usize,
    out: &mut O,
) {
    let (forward, zero) = (out.forward(), _mm256_setzero_si256());
    let (Some((head, tail)), Some((mut targets, target))) =
        (stage.split_at_checked(V), out.rows(0, 4, bh))
    else {
        return;
    };
    let mut target = Some(target);
    let mut ring = [zero; 4];
    ring[..V].copy_from_slice(head); // splot-copy-ok: seed sliding AVX2 register ring
    for &next in tail {
        let (Some(a), Some(b)) = (targets.next(), targets.next().or_else(|| target.take())) else {
            return;
        };
        let vals = word_value::<1, V>(O::PUT, words, |k| pair_tap::<C, V>(&ring, next, k));
        store_pair::<C>(t, O::row(a), O::row(b), vals, forward);
        ring = [ring[1], ring[2], ring[3], zero];
        ring[V - 1] = next;
    }
}

macro_rules! by_pair_h {
    ($c:expr, $n:expr, |$h:ident| $body:expr) => {{
        macro_rules! arm {
            ($v:literal) => {{
                const $h: usize = $v;
                $body
            }};
        }
        match $n {
            1 => arm!(1),
            2 => arm!(2),
            3 if $c == 8 => arm!(3),
            _ if $c == 8 => arm!(4),
            _ => arm!(2),
        }
    }};
}
use by_pair_h;

#[inline(never)]
#[target_feature(enable = "avx2")]
fn pair_block<const C: usize, O: LaneOut>(
    t: Avx2,
    block: &Block<'_, u8>,
    (hc, vc): (usize, usize),
    out: &mut O,
) {
    let (forward, zero) = (out.forward(), _mm256_setzero_si256());
    if hc > 0 && vc > 0 {
        let words = weights::<4>(block.vertical).1;
        let filter = by_taps!(hc, |H| Horizontal::new::<C, H>(
            t,
            block.horizontal.unwrap_or(&SKIPPED)
        ));
        with_avx2_stage(block.h / 2 + vc, |stg| {
            if by_pair_h!(C, hc, |H| h_stage_pair::<C, H>(t, block, &filter, stg)) {
                by_taps!(vc, |V| v_stage_pair::<C, O, V>(
                    t, stg, &words, block.h, out
                ));
            }
        });
        return;
    }
    let emit = |a: O::Row<'_>, b: O::Row<'_>, vals| {
        store_pair::<C>(t, O::row(a), O::row(b), vals, forward);
    };
    let narrow4 = |a: &[u8], b: &[u8]| {
        let w4 = |r: &[u8]| Some(i32::from_le_bytes(*r.first_chunk::<4>()?));
        Some(_mm256_castsi128_si256(_mm_cvtepu8_epi16(_mm_set_epi32(
            0,
            0,
            w4(b)?,
            w4(a)?,
        ))))
    };
    if vc == 0 {
        if hc == 0 {
            let line = |a: &[u8], b: &[u8]| {
                if C == 8 {
                    let w8 = |r: &[u8]| Some(i64::from_le_bytes(*r.first_chunk::<8>()?));
                    Some(_mm256_cvtepu8_epi16(_mm_set_epi64x(w8(b)?, w8(a)?)))
                } else {
                    narrow4(a, b)
                }
            };
            rows::pairs::<u8, _, _, O, 0>(
                block,
                out,
                2 * C,
                zero,
                line,
                |_, x| if O::PUT { x } else { _mm256_slli_epi16::<4>(x) },
                emit,
            );
            return;
        }
        by_pair_h!(C, hc, |H| {
            let filter = Horizontal::new::<C, H>(t, block.horizontal.unwrap_or(&SKIPPED));
            let line = |a: &[u8], b: &[u8]| {
                Some(horizontal_value::<0>(
                    O::PUT,
                    filter.sums::<H>(load_pair::<C>(t, a, b)?),
                ))
            };
            rows::pairs::<u8, _, _, O, 0>(block, out, 2 * C, zero, line, |_, x| x, emit);
        });
        return;
    }
    by_taps!(vc, |V| {
        let (bytes, words) = weights::<V>(block.vertical);
        let line = |a: &[u8], b: &[u8]| {
            if C == 8 {
                load_pair::<8>(t, a, b)
            } else {
                narrow4(a, b)
            }
        };
        let vert = |ring: &[__m256i; 4], next: __m256i| {
            let tap = |k| pair_tap::<C, V>(ring, next, k);
            if C == 8 {
                byte_value::<V>(O::PUT, &bytes, tap)
            } else {
                word_value::<0, V>(O::PUT, &words, tap)
            }
        };
        rows::pairs::<u8, _, _, O, V>(block, out, 2 * C, zero, line, vert, emit);
    });
}

enum Row<'r> {
    Bytes(&'r mut [u8]),
    Narrow(&'r mut [i16]),
    AverageNarrow(&'r [i16], &'r mut [u8]),
}

trait LaneOut: Out {
    fn row<'r>(row: Self::Row<'r>) -> Row<'r>
    where
        Self: 'r;
}

macro_rules! lane_outs {
    ($($out:ty => |$row:pat_param| $val:expr;)*) => {$(
        impl LaneOut for $out {
            #[inline(always)]
            fn row<'r>($row: Self::Row<'r>) -> Row<'r> where Self: 'r { $val }
        }
    )*};
}

lane_outs! {
    Put<'_, u8> => |row| Row::Bytes(row);
    Prep<'_, i16> => |row| Row::Narrow(row);
    Average<'_, i16, u8> => |(first, row)| Row::AverageNarrow(first, row);
}

#[inline]
#[target_feature(enable = "avx2")]
fn store16(t: Avx2, row: Row<'_>, values: __m256i, forward: i32) {
    match row {
        Row::Bytes(row) => bytes16(t, row, values),
        Row::Narrow(row) => {
            if let Some(slot) = row.first_chunk_mut::<16>() {
                i16x16::<Avx2>::simd_from(t, values).store_array(slot);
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

pub(super) static SKIPPED: Taps = Taps {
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
pub(in crate::subpel_mc) fn store_rows<const W: usize>(
    t: Avx2,
    output: &mut [u8],
    at: usize,
    stride: usize,
    values: __m256i,
) {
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
            for (r, w) in words.into_iter().enumerate() {
                if let Some(slot) = output
                    .get_mut(at + r * stride..)
                    .and_then(<[u8]>::first_chunk_mut::<4>)
                {
                    *slot = w.to_le_bytes();
                }
            }
        }
        8 => {
            for (r, w) in [_mm_cvtsi128_si64(lanes), _mm_extract_epi64::<1>(lanes)]
                .into_iter()
                .enumerate()
            {
                if let Some(slot) = output
                    .get_mut(at + r * stride..)
                    .and_then(<[u8]>::first_chunk_mut::<8>)
                {
                    *slot = w.to_le_bytes();
                }
            }
        }
        _ => {
            if let Some(slot) = output.get_mut(at..).and_then(<[u8]>::first_chunk_mut::<16>) {
                u8x16::<Avx2>::simd_from(t, lanes).store_array(slot);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subpel_mc::{
        InterpolationFilter,
        tests::{full_pel_params, reference_subpel},
    };
    use std::collections::BTreeSet;

    pub(in crate::subpel_mc) struct BytePutEntry {
        pub(in crate::subpel_mc) variant: &'static str,
        pub(in crate::subpel_mc) id: &'static str,
        pub(in crate::subpel_mc) isa: &'static str,
        pub(in crate::subpel_mc) admits: fn(&Block<'_, u8>) -> bool,
        pub(in crate::subpel_mc) call: fn(Avx2, &Block<'_, u8>, &mut [u8], usize) -> bool,
    }

    pub(in crate::subpel_mc) fn selected_byte_put(
        t: Avx2,
        block: &Block<'_, u8>,
        stride: usize,
    ) -> Option<&'static BytePutEntry> {
        let mut scratch = vec![0u8; block.h * stride];
        BYTE_PUT_KERNELS
            .iter()
            .find(|e| (e.admits)(block) && (e.call)(t, block, &mut scratch, stride))
    }

    #[test]
    fn declared_byte_put_entries_are_unique_and_fall_through_on_cell_decline() {
        let (mut vars, mut ids) = (BTreeSet::new(), BTreeSet::new());
        for e in BYTE_PUT_KERNELS {
            assert!(
                !e.variant.is_empty()
                    && !e.id.is_empty()
                    && vars.insert(e.variant)
                    && ids.insert(e.id)
            );
        }
        let Some(token) = crate::test_backend().avx2_token() else {
            return;
        };
        let input: Vec<u8> = (0..192)
            .map(|i| ((i * 73 + i / 12 * 29) & 0xff) as u8)
            .collect();
        let words: Vec<u16> = input.iter().copied().map(u16::from).collect();
        let mut p = full_pel_params(InterpolationFilter::Bilinear, 4, 4, 3, 4, 12, 16);
        (p.start_x, p.start_y) = (p.start_x + 320, p.start_y + 640);
        let win = crate::subpel_mc::block::Window::new(p.interp, 4, 4, [p.start_x, p.start_y]);
        let org = win.origin([12, 12, 16, 192], [0, 0, 11, 15]).unwrap();
        let blk = win.block(&input, 12, org);
        assert!(admits_put_cell(&blk) && !cell::put(token, &blk, blk.w, &mut [0xa5u8; 16], 4));
        assert_eq!(
            selected_byte_put(token, &blk, 4).map(|e| e.id),
            Some("subpel.byte-put.strips.avx2")
        );
        let mut out = [0xa5u8; 16];
        assert!(put(token, &blk, &mut out, 4));
        assert!(
            out.iter()
                .map(|&v| u16::from(v))
                .eq(reference_subpel(&words, 12, 16, &p))
        );
    }
}
