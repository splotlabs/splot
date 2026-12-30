// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Unscaled § 7.13.3.18 interpolation of 16-bit storage of `super` in AVX2 word lanes, on the validated rows of `rows`.

#![expect(clippy::inline_always, reason = "measured word-lane row helpers")]

use super::super::block::{Block, Sink, Taps};
use super::super::rows::{self, Average, Out, Prep, Put};
pub(super) use cells::{compound_cell, compound_windows, program};

pub(super) mod cells;
use core::arch::x86_64::*;
use core::cell::{Cell, RefCell};
use fearless_simd::{
    Avx2, SimdBase, SimdCombine, SimdFrom, SimdNarrow, SimdSplit, SimdWiden, i16x8, i16x16, i32x8,
    u8x32, u16x8, u16x16,
};

thread_local! {
    static STAGE: RefCell<Vec<__m256i>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn predict(t: Avx2, block: &Block<'_, u16>, sink: &mut Sink<'_>) {
    predict_lanes(t, block, sink);
}

#[inline]
#[target_feature(enable = "avx2")]
fn with_stage<R>(len: usize, f: impl FnOnce(&mut [__m256i]) -> R) -> R {
    STAGE.with(|cell| {
        let mut buf = cell.borrow_mut();
        if buf.len() < len {
            buf.resize(len, _mm256_setzero_si256());
        }
        f(&mut buf[..len])
    })
}

enum Row<'r> {
    Put(&'r mut [u16]),
    Prep(&'r mut [i16]),
    Avg(&'r [i16], &'r mut [u16]),
}

trait WordOut: Out {
    fn row<'r>(row: Self::Row<'r>) -> Row<'r>
    where
        Self: 'r;
}

macro_rules! word_outs {
    ($($ty:ty => |$p:pat_param| $e:expr;)*) => {$(
        impl WordOut for $ty {
            #[inline(always)]
            fn row<'r>($p: Self::Row<'r>) -> Row<'r> where Self: 'r { $e }
        }
    )*};
}

word_outs! {
    Put<'_, u16> => |r| Row::Put(r);
    Prep<'_, i16> => |r| Row::Prep(r);
    Average<'_, i16, u16> => |(p0, d)| Row::Avg(p0, d);
}

fearless_simd::kernel! {
    #[inline]
    fn predict_lanes(t: Avx2, blk: &Block<'_, u16>, sink: &mut Sink<'_>) {
        match sink {
            Sink::PutWide { output, stride, max } => {
                let mut out = Put::new(output, *stride);
                let (h, v) = (blk.horizontal.map(eighths), blk.vertical.map(eighths));
                if blk.w >= 16 && blk.stride > 16
                    && h.is_none_or(|x| x.is_some()) && v.is_none_or(|x| x.is_some())
                {
                    match (h.flatten(), v.flatten()) {
                        (Some(h), Some(v)) => bilinear::<_, true, 1>(t, blk, (h, v), *max, &mut out),
                        (Some(h), None) => bilinear::<_, true, 0>(t, blk, (h, (0, 0)), *max, &mut out),
                        (None, Some(v)) => bilinear::<_, false, 1>(t, blk, ((0, 0), v), *max, &mut out),
                        (None, None) => {}
                    }
                    return;
                }
                shapes(t, blk, *max, &mut out);
            }
            Sink::PrepNarrow { output, stride } => shapes(t, blk, 0, &mut Prep::new(output, *stride)),
            Sink::AverageWideNarrow { pred0, forward, output, stride, max } => {
                shapes(t, blk, *max, &mut Average::new(pred0, blk.w, *forward, output, *stride));
            }
            _ => {}
        }
    }
}

#[inline]
#[target_feature(enable = "avx2")]
fn shapes<O: WordOut>(t: Avx2, b: &Block<'_, u16>, max: u16, out: &mut O) {
    match (b.horizontal, b.vertical) {
        (Some(taps), None) => horizontal(t, b, taps, max, out),
        (None, Some(taps)) => by_taps!(taps.count.min(4), |P| vertical::<_, P>(
            t, b, taps, max, out
        )),
        (Some(ht), Some(vt)) => two_pass(t, b, (ht, vt), max, out),
        (None, None) => {}
    }
}

#[inline(always)]
pub(super) fn store_u16(t: Avx2, a: &mut [u16], b: Option<&mut [u16]>, v: __m128i) {
    rows::store_8(a, b, u16x8::<Avx2>::simd_from(t, v).to_array());
}

#[inline(always)]
fn store_u16x16(t: Avx2, row: &mut [u16], v: __m256i) {
    if let Some(slot) = row.first_chunk_mut::<16>() {
        u16x16::<Avx2>::simd_from(t, v).store_array(slot);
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
fn emit_16<const PO: i32, const PS: i32, const NS: i32>(
    t: Avx2,
    (max, aw): (__m256i, __m256i),
    row: Row<'_>,
    lo: __m256i,
    hi: __m256i,
) {
    match row {
        Row::Put(dst) => {
            let p = |x| _mm256_srai_epi32::<PS>(_mm256_add_epi32(x, _mm256_set1_epi32(PO)));
            store_u16x16(
                t,
                dst,
                _mm256_min_epu16(_mm256_packus_epi32(p(lo), p(hi)), max),
            );
        }
        Row::Prep(dst) => {
            let p1 = _mm256_packs_epi32(round_bias::<NS>(lo), round_bias::<NS>(hi));
            if let Some(slot) = dst.first_chunk_mut::<16>() {
                i16x16::<Avx2>::simd_from(t, p1).store_array(slot);
            }
        }
        Row::Avg(pred0, dst) => {
            let p0 = pred0
                .first_chunk::<16>()
                .map_or(i16x16::splat(t, 0), |l| i16x16::load_array_ref(t, l))
                .into();
            let p1 = _mm256_packs_epi32(round_bias::<NS>(lo), round_bias::<NS>(hi));
            let b = _mm256_set1_epi32((super::super::COMPOUND_BIAS_10BIT << 4) + 128);
            let bl = |x| _mm256_srai_epi32::<8>(_mm256_add_epi32(_mm256_madd_epi16(x, aw), b));
            let (l, h) = (
                bl(_mm256_unpacklo_epi16(p0, p1)),
                bl(_mm256_unpackhi_epi16(p0, p1)),
            );
            store_u16x16(t, dst, _mm256_min_epu16(_mm256_packus_epi32(l, h), max));
        }
    }
}

#[inline]
#[target_feature(enable = "avx2")]
fn avg_weights<O: Out>(out: &O) -> Option<__m256i> {
    if !O::AVERAGE {
        return Some(_mm256_setzero_si256());
    }
    let f = out.forward();
    Some(_mm256_set1_epi32(
        (f & 0xFFFF) | (i32::from(i16::try_from(16 - f).ok()?) << 16),
    ))
}

#[inline]
#[target_feature(enable = "avx2")]
pub(super) fn average(first: __m256i, sums: __m256i, fwd: i32) -> __m256i {
    if fwd == 8 {
        return round::<5>(_mm256_add_epi32(first, sums));
    }
    let d = _mm256_mullo_epi32(_mm256_sub_epi32(first, sums), _mm256_set1_epi32(fwd));
    round::<8>(_mm256_add_epi32(_mm256_slli_epi32::<4>(sums), d))
}

#[inline]
#[target_feature(enable = "avx2")]
fn store(
    t: Avx2,
    (fwd, max): (i32, __m128i),
    (a, b): (Row<'_>, Option<Row<'_>>),
    vals: __m256i,
    sums: __m256i,
) {
    let pack = |w: __m256i| {
        _mm_min_epu16(
            _mm_packus_epi32(_mm256_castsi256_si128(w), _mm256_extracti128_si256::<1>(w)),
            max,
        )
    };
    match (a, b) {
        (Row::Put(a), b) => store_u16(
            t,
            a,
            match b {
                Some(Row::Put(b)) => Some(b),
                _ => None,
            },
            pack(vals),
        ),
        (Row::Prep(a), b) => {
            let (lo, hi) = (i32x8::<Avx2>::simd_from(t, sums)
                - i32x8::splat(t, super::super::COMPOUND_BIAS_10BIT))
            .split();
            let v = lo.narrow(hi);
            match b {
                Some(Row::Prep(b)) => rows::store_pair(a, b, v.to_array()),
                _ => {
                    if let Some(slot) = a.first_chunk_mut::<8>() {
                        v.store_array(slot);
                    }
                }
            }
        }
        (Row::Avg(pa, da), b) => {
            let bias = i32x8::splat(t, super::super::COMPOUND_BIAS_10BIT);
            let (v, db) = match b {
                Some(Row::Avg(pb, db)) => {
                    let h = |s: &[i16]| s.first_chunk::<4>().copied().unwrap_or([0; 4]);
                    let ([a0, a1, a2, a3], [b0, b1, b2, b3]) = (h(pa), h(pb));
                    (
                        i16x8::load_array(t, [a0, a1, a2, a3, b0, b1, b2, b3]),
                        Some(db),
                    )
                }
                _ => (
                    pa.first_chunk::<8>()
                        .map_or(i16x8::splat(t, 0), |l| i16x8::load_array_ref(t, l)),
                    None,
                ),
            };
            let (lo, hi) = v.widen();
            store_u16(
                t,
                da,
                db,
                pack(average((lo.combine(hi) + bias).into(), sums, fwd)),
            );
        }
    }
}

#[inline]
#[target_feature(enable = "avx2")]
fn weights(taps: &Taps) -> [__m256i; 4] {
    taps.full.map(|pair| _mm256_set1_epi32(pair))
}

macro_rules! madds {
    ($pairs:expr, $weights:expr, $pair:expr) => {{
        let (pairs, weights, pair): (usize, &[__m256i; 4], _) = ($pairs, $weights, $pair);
        let mut sum = _mm256_madd_epi16(pair(0usize), weights[0]);
        if pairs > 1 {
            sum = _mm256_add_epi32(sum, _mm256_madd_epi16(pair(1usize), weights[1]));
            if pairs > 2 {
                sum = _mm256_add_epi32(sum, _mm256_madd_epi16(pair(2usize), weights[2]));
                if pairs > 3 {
                    sum = _mm256_add_epi32(sum, _mm256_madd_epi16(pair(3usize), weights[3]));
                }
            }
        }
        sum
    }};
}
pub(super) use madds;

macro_rules! by_taps {
    ($n:expr, |$k:ident| $body:expr) => {
        match $n {
            1 => {
                const $k: usize = 1;
                $body
            }
            2 => {
                const $k: usize = 2;
                $body
            }
            3 => {
                const $k: usize = 3;
                $body
            }
            _ => {
                const $k: usize = 4;
                $body
            }
        }
    };
}
pub(super) use by_taps;

#[inline]
#[target_feature(enable = "avx2")]
fn load8(t: Avx2, row: &[u16], k: usize) -> Option<__m128i> {
    Some(u16x8::load_array_ref(t, row.get(k..)?.first_chunk::<8>()?).into())
}

#[inline]
#[target_feature(enable = "avx2")]
pub(super) fn sums_of(
    p: usize,
    (at0, at1, at8): (__m128i, __m128i, __m128i),
    w: &[__m256i; 4],
) -> __m256i {
    let (low, high) = (
        _mm256_set_m128i(at1, at0),
        _mm256_set_m128i(_mm_srli_si128::<2>(at8), at8),
    );
    madds!(p, w, |k| match k {
        0 => low,
        1 => _mm256_alignr_epi8::<4>(high, low),
        2 => _mm256_alignr_epi8::<8>(high, low),
        _ => _mm256_alignr_epi8::<12>(high, low),
    })
}

#[inline]
#[target_feature(enable = "avx2")]
fn row_sums<const P: usize>(t: Avx2, row: &[u16], w: &[__m256i; 4]) -> Option<__m256i> {
    if P == 1 {
        let r = row.first_chunk::<9>()?;
        return Some(_mm256_madd_epi16(
            _mm256_set_m128i(load8(t, r, 1)?, load8(t, r, 0)?),
            w[0],
        ));
    }
    let r = row.first_chunk::<16>()?;
    Some(sums_of(
        P,
        (load8(t, r, 0)?, load8(t, r, 1)?, load8(t, r, 8)?),
        w,
    ))
}

#[inline]
#[target_feature(enable = "avx2")]
fn row_sums16<const P: usize>(
    t: Avx2,
    row: &[u16],
    w: &[__m256i; 4],
) -> Option<(__m256i, __m256i)> {
    if P == 1 {
        let r = row.first_chunk::<17>()?;
        let v0 = _mm256_set_m128i(load8(t, r, 8)?, load8(t, r, 0)?);
        let v1 = _mm256_set_m128i(load8(t, r, 9)?, load8(t, r, 1)?);
        return Some((
            _mm256_madd_epi16(_mm256_unpacklo_epi16(v0, v1), w[0]),
            _mm256_madd_epi16(_mm256_unpackhi_epi16(v0, v1), w[0]),
        ));
    }
    let [c0, c8, c16] = row.first_chunk::<24>()?.as_chunks::<8>().0 else {
        return None;
    };
    let (a0, a8, a16): (__m128i, __m128i, __m128i) = (
        u16x8::load_array_ref(t, c0).into(),
        u16x8::load_array_ref(t, c8).into(),
        u16x8::load_array_ref(t, c16).into(),
    );
    let (v0, v8) = (_mm256_set_m128i(a8, a0), _mm256_set_m128i(a16, a8));
    let v1 = _mm256_alignr_epi8::<2>(v8, v0);
    let v9 = _mm256_set_m128i(_mm_srli_si128::<2>(a16), _mm_alignr_epi8::<2>(a16, a8));
    let slide = |lo, hi, k| match k {
        0 => lo,
        1 => _mm256_alignr_epi8::<4>(hi, lo),
        2 => _mm256_alignr_epi8::<8>(hi, lo),
        _ => _mm256_alignr_epi8::<12>(hi, lo),
    };
    let (ev, od) = (
        madds!(P, w, |k| slide(v0, v8, k)),
        madds!(P, w, |k| slide(v1, v9, k)),
    );
    Some((_mm256_unpacklo_epi32(ev, od), _mm256_unpackhi_epi32(ev, od)))
}

#[inline(always)]
fn h_win(src: &[u16], st: usize, span: usize, reach: usize) -> Option<(&[u16], &[u16])> {
    (st >= reach)
        .then(|| src.get(..span + reach)?.split_at_checked(span))
        .flatten()
}

#[inline(never)]
#[target_feature(enable = "avx2")]
fn h_stage_16<const H: usize>(
    t: Avx2,
    src: &[u16],
    st: usize,
    w: &[__m256i; 4],
    dst: &mut [__m256i],
) -> bool {
    let Some((last_slot, slots)) = dst.split_last_mut() else {
        return false;
    };
    let Some((body, last)) = h_win(src, st, slots.len() * st, if H == 1 { 17 } else { 24 }) else {
        return false;
    };
    for (row, slot) in body.chunks_exact(st).zip(slots) {
        let Some((lo, hi)) = row_sums16::<H>(t, row, w) else {
            return false;
        };
        *slot = _mm256_packs_epi32(round::<3>(lo), round::<3>(hi));
    }
    let Some((lo, hi)) = row_sums16::<H>(t, last, w) else {
        return false;
    };
    *last_slot = _mm256_packs_epi32(round::<3>(lo), round::<3>(hi));
    true
}

#[inline(never)]
#[target_feature(enable = "avx2")]
fn h_stage_8<const H: usize>(
    t: Avx2,
    src: &[u16],
    st: usize,
    w: &[__m256i; 4],
    dst: &mut [__m256i],
) -> bool {
    let Some((last_slot, slots)) = dst.split_last_mut() else {
        return false;
    };
    let Some((body, last)) = h_win(src, st, (slots.len() + 1) * st, if H == 1 { 9 } else { 16 })
    else {
        return false;
    };
    let mut rows = body.chunks_exact(st);
    let Some(first) = rows.next().and_then(|r| row_sums::<H>(t, r, w)) else {
        return false;
    };
    let mut prev = round::<3>(first);
    for (row, slot) in rows.zip(slots) {
        let Some(x) = row_sums::<H>(t, row, w) else {
            return false;
        };
        let cur = round::<3>(x);
        *slot = pair(prev, cur);
        prev = cur;
    }
    let Some(x) = row_sums::<H>(t, last, w) else {
        return false;
    };
    *last_slot = pair(prev, round::<3>(x));
    true
}

const WORD_PAIRS: [[u8; 32]; 2] = {
    let (mut out, mut p) = ([[0; 32]; 2], 0);
    while p < 2 {
        let mut b = 0;
        while b < 32 {
            let l = b % 16;
            out[p][b] = (2 * (l / 4 + 2 * p + (l / 2) % 2) + l % 2) as u8;
            b += 1;
        }
        p += 1;
    }
    out
};

#[inline]
#[target_feature(enable = "avx2")]
fn pair_sums(
    t: Avx2,
    pairs: usize,
    (lo, hi): (&[u16], &[u16]),
    wts: &[__m256i; 4],
) -> Option<__m256i> {
    let low = _mm256_set_m128i(load8(t, hi, 0)?, load8(t, lo, 0)?);
    Some(pairs_of(t, pairs, (low, low), wts))
}

#[inline]
#[target_feature(enable = "avx2")]
pub(super) fn pairs_of(
    t: Avx2,
    p: usize,
    (lo, hi): (__m256i, __m256i),
    w: &[__m256i; 4],
) -> __m256i {
    let pat = |k: usize| -> __m256i { u8x32::load_array_ref(t, &WORD_PAIRS[k % 2]).into() };
    madds!(p, w, |k| _mm256_shuffle_epi8(
        if k < 2 { lo } else { hi },
        pat(k)
    ))
}

#[inline]
#[target_feature(enable = "avx2")]
pub(super) fn pair(prev: __m256i, next: __m256i) -> __m256i {
    _mm256_blend_epi16::<0b1010_1010>(prev, _mm256_slli_epi32::<16>(next))
}

#[inline]
#[target_feature(enable = "avx2")]
fn strip_line(last: &Cell<__m256i>, row: Option<__m256i>) -> Option<__m256i> {
    let row = row?;
    let p = pair(last.get(), row);
    last.set(row);
    Some(p)
}

#[inline]
#[target_feature(enable = "avx2")]
fn pair_line(last: &Cell<__m256i>, rows: Option<__m256i>) -> Option<__m256i> {
    let rows = rows?;
    let prev = last.get();
    last.set(rows);
    Some(pair(prev, _mm256_permute2x128_si256::<0x21>(prev, rows)))
}

#[inline]
#[target_feature(enable = "avx2")]
pub(super) fn interleave(x: __m256i) -> __m256i {
    _mm256_permutevar8x32_epi32(x, _mm256_setr_epi32(0, 4, 1, 5, 2, 6, 3, 7))
}

pub(super) fn eighths(taps: &Taps) -> Option<(i16, i16)> {
    let (a, b) = (taps.full[0] as i16, (taps.full[0] >> 16) as i16);
    (taps.count == 1 && a > 0 && b > 0 && a + b == 128 && a % 8 == 0 && b % 8 == 0)
        .then_some((a / 8, b / 8))
}

#[inline(never)]
#[target_feature(enable = "avx2")]
fn bilinear<O: WordOut, const H: bool, const V: usize>(
    t: Avx2,
    b: &Block<'_, u16>,
    (ac, dn): ((i16, i16), (i16, i16)),
    max: u16,
    out: &mut O,
) {
    let (max, zero) = (_mm256_set1_epi16(max as i16), _mm256_setzero_si256());
    let (h0, h1) = (_mm256_set1_epi16(ac.0), _mm256_set1_epi16(ac.1));
    let (v0, v1, sc) = (
        _mm256_set1_epi16(dn.0),
        _mm256_set1_epi16(dn.1),
        _mm256_set1_epi16(dn.0 << 11),
    );
    let load = |r: &[u16], k: usize| -> Option<__m256i> {
        Some(u16x16::load_array_ref(t, r.get(k..)?.first_chunk::<16>()?).into())
    };
    let line = |r: &[u16]| {
        let a = load(r, 0)?;
        if !H {
            return Some(a);
        }
        Some(_mm256_add_epi16(
            _mm256_mullo_epi16(a, h0),
            _mm256_mullo_epi16(load(r, 1)?, h1),
        ))
    };
    let vert = |ph: usize, ring: &[__m256i; 8], next: __m256i| {
        if V == 0 {
            return next;
        }
        let prev = ring[ph % 2];
        if !H {
            return _mm256_add_epi16(_mm256_mullo_epi16(prev, v0), _mm256_mullo_epi16(next, v1));
        }
        let d = _mm256_sub_epi16(prev, next);
        let near = _mm256_add_epi16(next, _mm256_mulhrs_epi16(d, sc));
        let low = _mm256_and_si256(
            _mm256_srli_epi16::<3>(_mm256_mullo_epi16(d, v0)),
            _mm256_set1_epi16(1),
        );
        _mm256_sub_epi16(near, low)
    };
    let emit = |r: O::Row<'_>, y| {
        if let Row::Put(dst) = O::row(r) {
            store_u16x16(
                t,
                dst,
                _mm256_min_epu16(
                    _mm256_srli_epi16::<4>(_mm256_add_epi16(y, _mm256_set1_epi16(8))),
                    max,
                ),
            );
        }
    };
    rows::strips::<_, _, _, _, V>(
        b,
        out,
        (16, if H { 17 } else { 16 }),
        zero,
        line,
        vert,
        emit,
    );
}

#[inline(never)]
#[target_feature(enable = "avx2")]
fn horizontal<O: WordOut>(t: Avx2, b: &Block<'_, u16>, taps: &Taps, max: u16, out: &mut O) {
    let (p, wts, zero) = (taps.count.min(4), weights(taps), _mm256_setzero_si256());
    let reach = if p == 1 { 17 } else { 24 };
    if max <= 1023
        && b.w >= 16
        && b.stride >= reach
        && let Some(aw) = avg_weights(out)
    {
        let cfg = (_mm256_set1_epi16(max as i16), aw);
        let emit = |r: O::Row<'_>, (lo, hi)| emit_16::<68, 7, 3>(t, cfg, O::row(r), lo, hi);
        by_taps!(p, |H| rows::strips::<_, _, _, _, 0>(
            b,
            out,
            (16, reach),
            (zero, zero),
            |r| row_sums16::<H>(t, r, &wts),
            |_, _, x| x,
            emit
        ));
        return;
    }
    let clip = (out.forward(), _mm_set1_epi16(max as i16));
    let put = |x| _mm256_srai_epi32::<7>(_mm256_add_epi32(x, _mm256_set1_epi32(68)));
    if b.w == 4 {
        let emit = |a: O::Row<'_>, b: O::Row<'_>, x| {
            store(t, clip, (O::row(a), Some(O::row(b))), put(x), round::<3>(x));
        };
        rows::pairs::<_, _, _, _, 0>(
            b,
            out,
            8,
            zero,
            |a, b| pair_sums(t, p.min(2), (a, b), &wts),
            |_, x| x,
            emit,
        );
        return;
    }
    let emit = |r: O::Row<'_>, x| {
        let x = interleave(x);
        store(t, clip, (O::row(r), None), put(x), round::<3>(x));
    };
    by_taps!(p, |H| rows::strips::<_, _, _, _, 0>(
        b,
        out,
        (8, if p == 1 { 9 } else { 16 }),
        zero,
        |r| row_sums::<H>(t, r, &wts),
        |_, _, x| x,
        emit
    ));
}

#[inline(never)]
#[target_feature(enable = "avx2")]
fn vertical<O: WordOut, const P: usize>(
    t: Avx2,
    b: &Block<'_, u16>,
    taps: &Taps,
    max: u16,
    out: &mut O,
) {
    let (wts, zero) = (weights(taps), _mm256_setzero_si256());
    if b.w >= 16
        && b.stride >= 16
        && let Some(aw) = avg_weights(out)
    {
        let cfg = (_mm256_set1_epi16(max as i16), aw);
        let line = |r: &[u16]| Some(u16x16::load_array_ref(t, r.first_chunk::<16>()?).into());
        let vert = |ph, ring: &[__m256i; 8], next| {
            let tap = |k| {
                if k + 1 < 2 * P {
                    ring[(ph + k) % (2 * P)]
                } else {
                    next
                }
            };
            (
                madds!(P, &wts, |p| _mm256_unpacklo_epi16(
                    tap(2 * p),
                    tap(2 * p + 1)
                )),
                madds!(P, &wts, |p| _mm256_unpackhi_epi16(
                    tap(2 * p),
                    tap(2 * p + 1)
                )),
            )
        };
        let emit = |r: O::Row<'_>, (lo, hi)| emit_16::<64, 7, 3>(t, cfg, O::row(r), lo, hi);
        rows::strips::<_, _, _, _, P>(b, out, (16, 16), zero, line, vert, emit);
        return;
    }
    let (clip, last) = ((out.forward(), _mm_set1_epi16(max as i16)), Cell::new(zero));
    if b.w == 4 {
        rows::pairs::<_, _, _, _, P>(
            b,
            out,
            8,
            zero,
            |a, b| {
                pair_line(
                    &last,
                    Some(_mm256_cvtepu16_epi32(_mm_unpacklo_epi64(
                        load8(t, a, 0)?,
                        load8(t, b, 0)?,
                    ))),
                )
            },
            |ring, next| madds!(P, &wts, |p| if p + 1 < P { ring[p + 1] } else { next }),
            |a, b, y| {
                store(
                    t,
                    clip,
                    (O::row(a), Some(O::row(b))),
                    round::<7>(y),
                    round::<3>(y),
                );
            },
        );
        return;
    }
    rows::strips::<_, _, _, _, P>(
        b,
        out,
        (8, 8),
        zero,
        |r| strip_line(&last, Some(_mm256_cvtepu16_epi32(load8(t, r, 0)?))),
        |ph, ring, next| {
            madds!(P, &wts, |p| if p + 1 < P {
                ring[(ph + 2 * p + 1) % (2 * P)]
            } else {
                next
            })
        },
        |r, y| store(t, clip, (O::row(r), None), round::<7>(y), round::<3>(y)),
    );
}

#[inline(always)]
fn drive_v<O: WordOut, const W: usize, const N: usize>(
    stage: &[__m256i],
    head_len: usize,
    (col, h): (usize, usize),
    out: &mut O,
    mut ring: [__m256i; N],
    mut step: impl FnMut(&mut [__m256i; N], Row<'_>, __m256i, bool),
) {
    let Some((head, tail)) = stage.split_at_checked(head_len) else {
        return;
    };
    let Some((&last_next, body)) = tail.split_last() else {
        return;
    };
    let Some((targets, last)) = out.rows(col, W, h) else {
        return;
    };
    ring[..head_len].copy_from_slice(head); // splot-copy-ok: seed sliding AVX2 register ring
    for (&next, row) in body.iter().zip(targets) {
        step(&mut ring, O::row(row), next, true);
    }
    step(&mut ring, O::row(last), last_next, false);
}

#[inline(never)]
#[target_feature(enable = "avx2")]
fn v_stage_16<O: WordOut, const V: usize>(
    t: Avx2,
    stage: &[__m256i],
    vw: &[__m256i; 4],
    cfg: (__m256i, __m256i),
    span: (usize, usize),
    out: &mut O,
) {
    let zero = _mm256_setzero_si256();
    drive_v::<O, 16, 8>(
        stage,
        2 * V - 1,
        span,
        out,
        [zero; 8],
        |ring, row, next, shift| {
            let tap = |k: usize| if k + 1 < 2 * V { ring[k] } else { next };
            let lo = madds!(V, vw, |p| _mm256_unpacklo_epi16(tap(2 * p), tap(2 * p + 1)));
            let hi = madds!(V, vw, |p| _mm256_unpackhi_epi16(tap(2 * p), tap(2 * p + 1)));
            emit_16::<1024, 11, 7>(t, cfg, row, lo, hi);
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
fn v_stage_8<O: WordOut, const V: usize>(
    t: Avx2,
    stage: &[__m256i],
    vw: &[__m256i; 4],
    clip: (i32, __m128i),
    span: (usize, usize),
    out: &mut O,
) {
    let zero = _mm256_setzero_si256();
    drive_v::<O, 8, 6>(
        stage,
        2 * V - 2,
        span,
        out,
        [zero; 6],
        |ring, row, next, shift| {
            let y = interleave(madds!(V, vw, |p| if p + 1 < V {
                ring[2 * p]
            } else {
                next
            }));
            store(t, clip, (row, None), round::<11>(y), round::<7>(y));
            if shift && V > 1 {
                *ring = [ring[1], ring[2], ring[3], ring[4], ring[5], zero];
                ring[2 * V - 3] = next;
            }
        },
    );
}

#[inline(never)]
#[target_feature(enable = "avx2")]
fn two_pass_4<O: WordOut, const V: usize>(
    t: Avx2,
    b: &Block<'_, u16>,
    h: usize,
    (hw, vw): (&[__m256i; 4], &[__m256i; 4]),
    clip: (i32, __m128i),
    out: &mut O,
) {
    let (zero, last) = (_mm256_setzero_si256(), Cell::new(_mm256_setzero_si256()));
    rows::pairs::<_, _, _, _, V>(
        b,
        out,
        8,
        zero,
        |a, b| {
            pair_line(
                &last,
                pair_sums(t, h.min(2), (a, b), hw).map(|x| round::<3>(x)),
            )
        },
        |ring, next| madds!(V, vw, |p| if p + 1 < V { ring[p + 1] } else { next }),
        |a, b, y| {
            store(
                t,
                clip,
                (O::row(a), Some(O::row(b))),
                round::<11>(y),
                round::<7>(y),
            );
        },
    );
}

#[inline(never)]
#[target_feature(enable = "avx2")]
fn two_pass<O: WordOut>(
    t: Avx2,
    blk: &Block<'_, u16>,
    (ht, vt): (&Taps, &Taps),
    max: u16,
    out: &mut O,
) {
    let (hc, vc) = (ht.count.min(4), vt.count.min(4));
    let (hw, vw) = (weights(ht), weights(vt));
    let (bw, bh, st) = (blk.w, blk.h, blk.stride);
    let reach = if hc == 1 { 17 } else { 24 };
    if max <= 1023
        && bw >= 16
        && st >= reach
        && let Some(aw) = avg_weights(out)
    {
        let cfg = (_mm256_set1_epi16(max as i16), aw);
        with_stage(bh + 2 * vc - 1, |stg| {
            for col in (0..bw).step_by(16).map(|c| c.min(bw - 16)) {
                let Some(src) = blk.source.get(blk.origin + col..) else {
                    return;
                };
                if !by_taps!(hc, |H| h_stage_16::<H>(t, src, st, &hw, stg)) {
                    return;
                }
                by_taps!(vc, |V| v_stage_16::<O, V>(t, stg, &vw, cfg, (col, bh), out));
            }
        });
        return;
    }
    let clip = (out.forward(), _mm_set1_epi16(max as i16));
    if bw == 4 {
        by_taps!(vc, |V| two_pass_4::<O, V>(
            t,
            blk,
            hc,
            (&hw, &vw),
            clip,
            out
        ));
        return;
    }
    with_stage(bh + 2 * vc - 2, |stg| {
        for col in (0..bw).step_by(8).map(|c| c.min(bw - 8)) {
            let Some(src) = blk.source.get(blk.origin + col..) else {
                return;
            };
            if !by_taps!(hc, |H| h_stage_8::<H>(t, src, st, &hw, stg)) {
                return;
            }
            by_taps!(vc, |V| v_stage_8::<O, V>(t, stg, &vw, clip, (col, bh), out));
        }
    });
}
