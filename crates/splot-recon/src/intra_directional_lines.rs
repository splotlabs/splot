// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! § 7.13.2.8 directional prediction over `u8` and `u16` edges.

use fearless_simd::{Bytes as _, Simd, SimdBase, i16x16, i32x8, u8x16, u16x8, u16x16, u32x4};
#[cfg(target_arch = "x86_64")]
use fearless_simd::{SimdFrom, u8x32};
use splot_core::simd::SimdBackend;

use super::{
    DR_INTERP_FILTER, DirectionalAngleBranch, IntraMiddleDirectionalAngle, directional_shift,
};
use crate::intra_dc_math::IntraLaneSample;
use crate::{IntraRectBlockSize, ReconError, Result};

#[cfg(target_arch = "x86_64")]
#[path = "intra_directional_lines/avx512.rs"]
pub(crate) mod avx512;

pub(crate) const PADDED_LEN: usize = 256;
const MAX_SIDE: usize = 64;
const OVER_READ: usize = 40;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LineFilter {
    Idif,
    Bilinear,
}

impl LineFilter {
    fn taps(self, shift: u16) -> Option<[i8; 4]> {
        (shift != 0).then(|| TAPS[self as usize][usize::from(shift & 31)])
    }
}

/// Taps by [`LineFilter`] and sub-sample shift; shift 0 is a copy.
static TAPS: [[[i8; 4]; 32]; 2] = {
    let mut taps = [[[0i8; 4]; 32]; 2];
    let mut shift = 1;
    while shift < 32 {
        let [a, b, c, d] = DR_INTERP_FILTER[shift];
        taps[LineFilter::Idif as usize][shift] = [a as i8, b as i8, c as i8, d as i8];
        let far = 4 * shift as i8;
        taps[LineFilter::Bilinear as usize][shift] = [0, (128 - 4 * shift) as i8, far, 0];
        shift += 1;
    }
    taps
};

#[inline]
fn small_lanes<S: Simd, P: LineSample>(
    simd: S,
    lanes: &SmallLanes<P>,
    filter: LineFilter,
    max: u16,
) -> u16x16<S> {
    splot_core::in_scope!(simd, {
        let load = |t: usize| P::load16(simd, &lanes.taps[t]);
        let weight = |t: usize| u16x16::load_array_ref(simd, &lanes.weights[t]);
        if filter == LineFilter::Bilinear {
            (load(1) * (weight(1) >> 2) + load(2) * (weight(2) >> 2) + 16) >> 5
        } else if P::MAX_VALUE == 255 {
            let tap = |k| load(k) * weight(k);
            let sum = tap(0) + tap(1) + tap(2) + tap(3) + (LINE_BIAS * 128 + 64);
            simd.saturating_sub_u16x16(sum >> 7, u16x16::splat(simd, LINE_BIAS))
                .min(255)
        } else {
            let dot = |a, b| {
                let (lo, hi) = simd.interleave_u16x16(load(a), load(b));
                let (wl, wh) = simd.interleave_u16x16(weight(a), weight(b));
                [
                    simd.pairwise_dot_product_i16x16(lo.bitcast(), wl.bitcast()),
                    simd.pairwise_dot_product_i16x16(hi.bitcast(), wh.bitcast()),
                ]
            };
            let (x, y) = (dot(0, 1), dot(2, 3));
            let half = |i: usize| ((x[i] + y[i] + 64) >> 7).max(0).min(i32::from(max));
            simd.narrow_i32x8(half(0), half(1)).bitcast()
        }
    })
}
#[cfg(target_arch = "x86_64")]
#[inline]
fn pack_avx2_taps([a, b, c, d]: [i8; 4]) -> [i16; 2] {
    [
        i16::from_le_bytes([a as u8, b as u8]),
        i16::from_le_bytes([c as u8, d as u8]),
    ]
}

#[cfg(target_arch = "x86_64")]
#[inline]
const fn short_avx2_line(len: usize) -> bool {
    len <= 16
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn filter_u8_avx2(token: fearless_simd::Avx2, window: &[u8], taps: [i8; 4], out: &mut [u8]) {
    let [pair01, pair23] = pack_avx2_taps(taps);
    if short_avx2_line(out.len()) {
        short_line_avx2(token, window, pair01, pair23, out);
    } else {
        full_line_avx2(token, window, pair01, pair23, out);
    }
}

pub(super) trait LineSample: IntraLaneSample + Default {
    fn filter<S: Simd>(
        simd: S,
        #[cfg(target_arch = "x86_64")] avx2: Option<fearless_simd::Avx2>,
        backend: SimdBackend,
        window: &[Self],
        filter: LineFilter,
        taps: [i8; 4],
        max: u16,
        out: &mut [Self],
    );

    fn try_block_lines(
        #[cfg(target_arch = "x86_64")] avx2: Option<fearless_simd::Avx2>,
        backend: SimdBackend,
        edge: &PaddedEdge<Self>,
        request: (LineFilter, usize, usize),
        len: usize,
        count: usize,
        out: &mut [Self],
        stride: usize,
    ) -> bool;

    fn copy(window: &[Self], out: &mut [Self]);

    fn transpose<S: Simd>(
        simd: S,
        backend: SimdBackend,
        width: usize,
        height: usize,
        columns: &[Self],
        output: &mut [Self],
        stride: usize,
    );
}

impl LineSample for u8 {
    #[inline(always)]
    fn filter<S: Simd>(
        simd: S,
        #[cfg(target_arch = "x86_64")] avx2: Option<fearless_simd::Avx2>,
        backend: SimdBackend,
        window: &[u8],
        _filter: LineFilter,
        taps: [i8; 4],
        _max: u16,
        out: &mut [u8],
    ) {
        #[cfg(target_arch = "x86_64")]
        if let Some(v4) = backend.avx512_v4()
            && out.len() >= 33
        {
            crate::avx512_v4::directional_full_line_u8(v4, window, taps, out);
            return;
        }
        #[cfg(not(target_arch = "x86_64"))]
        let _ = backend;
        #[cfg(target_arch = "x86_64")]
        if let Some(token) = avx2 {
            filter_u8_avx2(token, window, taps, out);
            return;
        }
        line_lanes(simd, window, taps, out);
    }

    #[inline]
    fn try_block_lines(
        #[cfg(target_arch = "x86_64")] avx2: Option<fearless_simd::Avx2>,
        backend: SimdBackend,
        edge: &PaddedEdge<u8>,
        (filter, step, mrl): (LineFilter, usize, usize),
        len: usize,
        count: usize,
        out: &mut [u8],
        stride: usize,
    ) -> bool {
        #[cfg(target_arch = "x86_64")]
        if let Some(v4) = backend.avx512_v4()
            && (len == 64 || (len == 32 && count >= 2 && count.is_multiple_of(2)))
            && (count == 0 || (count - 1) * stride + len <= out.len())
            && edge.end + len + OVER_READ <= PADDED_LEN
        {
            crate::avx512_v4::directional_block_u8(
                v4,
                &edge.samples,
                edge.end,
                filter,
                step,
                mrl,
                len,
                count,
                out,
                stride,
            );
            return true;
        }
        #[cfg(target_arch = "x86_64")]
        if len == 16
            && count >= 2
            && (count - 1) * stride + 16 <= out.len()
            && edge.end + 16 + OVER_READ <= PADDED_LEN
            && let Some(token) = avx2
        {
            block_lines_u8_16_avx2(
                token,
                &edge.samples,
                edge.end,
                filter,
                step,
                mrl,
                count,
                out,
                stride,
            );
            return true;
        }
        let _ = (backend, edge, filter, step, mrl, len, count, out, stride);
        false
    }

    #[inline]
    fn copy(window: &[u8], out: &mut [u8]) {
        store_chunks::<u8, 16>(out, |at| window_chunk(window, at));
    }

    #[inline]
    fn transpose<S: Simd>(
        simd: S,
        backend: SimdBackend,
        width: usize,
        height: usize,
        columns: &[u8],
        output: &mut [u8],
        stride: usize,
    ) {
        #[cfg(target_arch = "x86_64")]
        if let Some(v4) = backend.avx512_v4()
            && width >= 16
            && height >= 16
            && width * height >= 512
            && width.is_multiple_of(16)
            && height.is_multiple_of(16)
        {
            crate::avx512_v4::directional_transpose_u8(v4, width, height, columns, output, stride);
            return;
        }
        #[cfg(not(target_arch = "x86_64"))]
        let _ = backend;
        #[cfg(target_arch = "x86_64")]
        if width >= 8
            && height >= 16
            && width.is_multiple_of(8)
            && height.is_multiple_of(16)
            && let Some(token) = simd.level().as_avx2()
        {
            transpose_tiles_u8_avx2(token, width, height, columns, output, stride);
            return;
        }
        transpose_tiles(simd, width, height, columns, output, stride);
    }
}

impl LineSample for u16 {
    #[inline(always)]
    fn filter<S: Simd>(
        simd: S,
        #[cfg(target_arch = "x86_64")] _avx2: Option<fearless_simd::Avx2>,
        _backend: SimdBackend,
        window: &[u16],
        filter: LineFilter,
        taps: [i8; 4],
        max: u16,
        out: &mut [u16],
    ) {
        if filter == LineFilter::Bilinear {
            let weights = bilinear_weights_u16(taps);
            bilinear_lanes_u16(simd, window, weights, out);
            return;
        }
        line_lanes_u16(simd, window, taps, max, out);
    }

    #[inline]
    fn try_block_lines(
        #[cfg(target_arch = "x86_64")] _avx2: Option<fearless_simd::Avx2>,
        _backend: SimdBackend,
        _edge: &PaddedEdge<u16>,
        _request: (LineFilter, usize, usize),
        _len: usize,
        _count: usize,
        _out: &mut [u16],
        _stride: usize,
    ) -> bool {
        false
    }

    #[inline]
    fn copy(window: &[u16], out: &mut [u16]) {
        store_chunks::<u16, 8>(out, |at| window_chunk(window, at));
    }

    #[inline]
    fn transpose<S: Simd>(
        simd: S,
        backend: SimdBackend,
        width: usize,
        height: usize,
        columns: &[u16],
        output: &mut [u16],
        stride: usize,
    ) {
        #[cfg(target_arch = "x86_64")]
        if let Some(v4) = backend.avx512_v4()
            && width >= 16
            && height >= 16
            && width * height >= 512
            && width.is_multiple_of(16)
            && height.is_multiple_of(16)
        {
            crate::avx512_v4::directional_transpose_u16(v4, width, height, columns, output, stride);
            return;
        }
        #[cfg(not(target_arch = "x86_64"))]
        let _ = backend;
        #[cfg(target_arch = "x86_64")]
        if width >= 8
            && height >= 16
            && width.is_multiple_of(8)
            && height.is_multiple_of(16)
            && let Some(token) = simd.level().as_avx2()
        {
            transpose_tiles_u16_avx2(token, width, height, columns, output, stride);
            return;
        }
        transpose_tiles_u16(simd, width, height, columns, output, stride);
    }
}

/// A directional edge that repeats its last sample far enough for every line.
pub(super) struct PaddedEdge<P: LineSample> {
    samples: [P; PADDED_LEN],
    end: usize,
    max: u16,
}

impl<P: LineSample> PaddedEdge<P> {
    pub(super) fn new(edge: &[P], front: usize, max: u16) -> Result<Self> {
        let overflow = || ReconError::ArithmeticOverflow {
            context: "directional padded edge length",
        };
        let &last = edge.last().ok_or_else(overflow)?;
        let mut samples = [last; PADDED_LEN];
        samples
            .get_mut(front..front + edge.len())
            .filter(|_| front + edge.len() + MAX_SIDE + OVER_READ <= PADDED_LEN)
            .ok_or_else(overflow)?
            .copy_from_slice(edge); // splot-copy-ok: pad the directional edge for the line kernels
        Ok(Self {
            samples,
            end: front + edge.len() - 1,
            max,
        })
    }

    #[inline(always)]
    pub(super) fn line<S: Simd>(
        &self,
        simd: S,
        #[cfg(target_arch = "x86_64")] avx2: Option<fearless_simd::Avx2>,
        backend: SimdBackend,
        filter: LineFilter,
        first: usize,
        shift: u16,
        out: &mut [P],
    ) -> Result<()> {
        if out.is_empty() {
            return Ok(());
        }
        let window = self
            .samples
            .get(first..first + out.len() + OVER_READ)
            .ok_or(ReconError::ArithmeticOverflow {
                context: "directional line window",
            })?;
        let Some(taps) = filter.taps(shift) else {
            P::copy(&window[1..], out);
            return Ok(());
        };
        P::filter(
            simd,
            #[cfg(target_arch = "x86_64")]
            avx2,
            backend,
            window,
            filter,
            taps,
            self.max,
            out,
        );
        Ok(())
    }
}

const LINE_BIAS: u16 = 48;

#[inline(always)]
fn line_lanes<S: Simd>(simd: S, window: &[u8], taps: [i8; 4], out: &mut [u8]) {
    let taps = taps.map(|tap| i16::from(tap) as u16);
    let bias = u16x16::splat(simd, LINE_BIAS);
    store_chunks::<u8, 16>(
        out,
        #[inline(always)]
        |at| {
            let load = {
                #[inline(always)]
                |tap: usize| {
                    let (low, high) =
                        simd.widen_u8x16(u8x16::from_slice(simd, &window[at + tap..at + tap + 16]));
                    simd.combine_u16x8(low, high)
                }
            };
            let sum = load(0) * taps[0]
                + load(1) * taps[1]
                + load(2) * taps[2]
                + load(3) * taps[3]
                + (LINE_BIAS * 128 + 64);
            let values = simd.saturating_sub_u16x16(sum >> 7, bias).min(255);
            let (low, high) = simd.split_u16x16(values);
            simd.relaxed_narrow_u16x8(low, high).into()
        },
    );
}

#[inline(always)]
fn store_chunks<P: Copy, const N: usize>(out: &mut [P], mut lanes: impl FnMut(usize) -> [P; N]) {
    let len = out.len();
    if len < N {
        if len > 0 {
            store_short(out, &lanes(0));
        }
        return;
    }
    let mut at = 0;
    while let Some(chunk) = out.get_mut(at..).and_then(<[P]>::first_chunk_mut::<N>) {
        *chunk = lanes(at);
        at += N;
    }
    if at < len
        && let Some(chunk) = out.last_chunk_mut::<N>()
    {
        *chunk = lanes(len - N);
    }
}

#[inline]
fn window_chunk<P: Copy + Default, const N: usize>(window: &[P], at: usize) -> [P; N] {
    window
        .get(at..)
        .and_then(<[P]>::first_chunk::<N>)
        .copied()
        .unwrap_or([P::default(); N])
}

#[inline(always)]
fn store_short<P: Copy, const N: usize>(out: &mut [P], lanes: &[P; N]) {
    fn pair<P: Copy, const W: usize>(out: &mut [P], lanes: &[P]) {
        let len = out.len();
        if let (Some(head), Some(from)) = (out.first_chunk_mut::<W>(), lanes.first_chunk::<W>()) {
            *head = *from;
        }
        if let (Some(tail), Some(from)) = (
            out.last_chunk_mut::<W>(),
            lanes.get(len - W..).and_then(<[P]>::first_chunk::<W>),
        ) {
            *tail = *from;
        }
    }
    match out.len() {
        0 => {}
        1 => out[0] = lanes[0],
        2..=3 => pair::<P, 2>(out, lanes),
        4..=7 => pair::<P, 4>(out, lanes),
        8..=15 => pair::<P, 8>(out, lanes),
        16..=31 => pair::<P, 16>(out, lanes),
        _ => pair::<P, 32>(out, lanes),
    }
}

#[inline(always)]
fn line_lanes_u16<S: Simd>(simd: S, window: &[u16], taps: [i8; 4], max: u16, out: &mut [u16]) {
    splot_core::in_scope!(simd, {
        let pair = {
            #[inline(always)]
            |low: i8, high: i8| {
                i32x8::splat(simd, i32::from(low as i16 as u16) | i32::from(high) << 16)
                    .bitcast::<i16x16<S>>()
            }
        };
        let (taps01, taps23) = (pair(taps[0], taps[1]), pair(taps[2], taps[3]));
        let max = i32::from(max);
        store_chunks::<u16, 8>(
            out,
            #[inline(always)]
            |at| {
                let load = {
                    #[inline(always)]
                    |tap: usize| u16x8::from_slice(simd, &window[at + tap..at + tap + 8])
                };
                let madd = {
                    #[inline(always)]
                    |near: u16x8<S>, far: u16x8<S>, weights: i16x16<S>| {
                        let pairs = simd.combine_u16x8(
                            simd.zip_low_u16x8(near, far),
                            simd.zip_high_u16x8(near, far),
                        );
                        simd.pairwise_dot_product_i16x16(pairs.bitcast::<i16x16<S>>(), weights)
                    }
                };
                let sum = madd(load(0), load(1), taps01) + madd(load(2), load(3), taps23);
                #[cfg(target_arch = "x86_64")]
                if let Some(t) = simd.level().as_avx2() {
                    use core::arch::x86_64::*;
                    use fearless_simd::SimdInto;
                    fearless_simd::kernel!(
                        /// A saturating pack combines the two halves and clips negative filter values to zero.
                        #[inline]
                        fn round_line(_t: Avx2, sum: __m256i, max: i32) -> __m128i {
                            let pixels = _mm256_srai_epi32::<7>(_mm256_add_epi32(
                                sum,
                                _mm256_set1_epi32(64),
                            ));
                            let packed = _mm_packus_epi32(
                                _mm256_castsi256_si128(pixels),
                                _mm256_extracti128_si256::<1>(pixels),
                            );
                            _mm_min_epu16(packed, _mm_set1_epi16(max as i16))
                        }
                    );
                    let lanes: u16x8<S> = round_line(t, sum.into(), max).simd_into(simd);
                    return lanes.into();
                }
                let values = ((sum + 64) >> 7).max(0).min(max);
                let (low, high) = simd.split_u32x8(values.bitcast());
                simd.relaxed_narrow_u32x4(low, high).into()
            },
        );
    });
}

#[inline]
fn bilinear_weights_u16(taps: [i8; 4]) -> [u16; 2] {
    [taps[1], taps[2]].map(|tap| tap as u8 as u16 >> 2)
}

#[inline(always)]
fn bilinear_lanes_u16<S: Simd>(simd: S, window: &[u16], [near, far]: [u16; 2], out: &mut [u16]) {
    splot_core::in_scope!(simd, {
        store_chunks::<u16, 16>(
            out,
            #[inline(always)]
            |at| {
                let load = {
                    #[inline(always)]
                    |tap: usize| u16x16::from_slice(simd, &window[at + tap..at + tap + 16])
                };
                #[cfg(target_arch = "x86_64")]
                if let Some(t) = simd.level().as_avx2() {
                    use core::arch::x86_64::*;
                    use fearless_simd::SimdInto;
                    fearless_simd::kernel!(
                        /// Non-copy shifts are 1..=31. Moving the weight to Q15 rounds the signed difference in one multiply.
                        #[inline]
                        fn interpolate(_t: Avx2, a: __m256i, b: __m256i, far: u16) -> __m256i {
                            let weight = _mm256_set1_epi16((far << 10) as i16);
                            let delta = _mm256_mulhrs_epi16(_mm256_sub_epi16(b, a), weight);
                            _mm256_add_epi16(a, delta)
                        }
                    );
                    let result: u16x16<S> =
                        interpolate(t, load(1).into(), load(2).into(), far).simd_into(simd);
                    return result.into();
                }
                ((load(1) * near + load(2) * far + 16) >> 5).into()
            },
        );
    });
}

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    #[inline]
    fn full_line_avx2(token: Avx2, window: &[u8], pair01: i16, pair23: i16, out: &mut [u8]) {
        use core::arch::x86_64::{
            __m128i, __m256i, _mm256_adds_epi16, _mm256_castsi256_si128, _mm256_extracti128_si256,
            _mm256_maddubs_epi16, _mm256_mulhrs_epi16, _mm256_packus_epi16, _mm256_set_m128i,
            _mm256_set1_epi16, _mm256_unpackhi_epi8, _mm256_unpacklo_epi8,
        };
        let taps01 = _mm256_set1_epi16(pair01);
        let taps23 = _mm256_set1_epi16(pair23);
        let round = _mm256_set1_epi16(256);
        let filter = |[x0, x1, x2, x3]: [__m256i; 4]| -> u8x32<fearless_simd::Avx2> {
            let low = _mm256_adds_epi16(
                _mm256_maddubs_epi16(_mm256_unpacklo_epi8(x0, x1), taps01),
                _mm256_maddubs_epi16(_mm256_unpacklo_epi8(x2, x3), taps23),
            );
            let high = _mm256_adds_epi16(
                _mm256_maddubs_epi16(_mm256_unpackhi_epi8(x0, x1), taps01),
                _mm256_maddubs_epi16(_mm256_unpackhi_epi8(x2, x3), taps23),
            );
            u8x32::simd_from(
                token,
                _mm256_packus_epi16(
                    _mm256_mulhrs_epi16(low, round),
                    _mm256_mulhrs_epi16(high, round),
                ),
            )
        };
        let len = out.len();
        if len < 32 {
            let tail = len - 16;
            let (first, second) = (&window[..19], &window[tail..tail + 19]);
            let half = |lanes: &[u8], tap: usize| -> __m128i {
                u8x16::from_slice(token, &lanes[tap..tap + 16]).into()
            };
            let packed: __m256i = filter(
                [0, 1, 2, 3].map(|tap| _mm256_set_m128i(half(second, tap), half(first, tap))),
            )
            .into();
            let head = u8x16::simd_from(token, _mm256_castsi256_si128(packed));
            let last = u8x16::simd_from(token, _mm256_extracti128_si256::<1>(packed));
            if let Some(lanes) = out.first_chunk_mut::<16>() {
                *lanes = head.into();
            }
            if let Some(lanes) = out.last_chunk_mut::<16>() {
                *lanes = last.into();
            }
            return;
        }
        store_chunks::<u8, 32>(out, |at| {
            filter(
                [0, 1, 2, 3]
                    .map(|tap| u8x32::from_slice(token, &window[at + tap..at + tap + 32]).into()),
            )
            .into()
        });
    }
);

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    #[inline]
    fn short_line_avx2(token: Avx2, window: &[u8], pair01: i16, pair23: i16, out: &mut [u8]) {
        use core::arch::x86_64::{
            __m128i, _mm_adds_epi16, _mm_cvtsi128_si64, _mm_extract_epi64, _mm_maddubs_epi16,
            _mm_mulhrs_epi16, _mm_packus_epi16, _mm_set1_epi16, _mm_unpackhi_epi8,
            _mm_unpacklo_epi8, _mm_unpacklo_epi64,
        };
        let (taps01, taps23) = (_mm_set1_epi16(pair01), _mm_set1_epi16(pair23));
        let round = _mm_set1_epi16(256);
        let filter = |[x0, x1, x2, x3]: [__m128i; 4]| -> __m128i {
            let low = _mm_adds_epi16(
                _mm_maddubs_epi16(_mm_unpacklo_epi8(x0, x1), taps01),
                _mm_maddubs_epi16(_mm_unpacklo_epi8(x2, x3), taps23),
            );
            let high = _mm_adds_epi16(
                _mm_maddubs_epi16(_mm_unpackhi_epi8(x0, x1), taps01),
                _mm_maddubs_epi16(_mm_unpackhi_epi8(x2, x3), taps23),
            );
            _mm_packus_epi16(_mm_mulhrs_epi16(low, round), _mm_mulhrs_epi16(high, round))
        };
        let half = |lanes: &[u8], tap: usize| -> __m128i {
            u8x16::from_slice(token, &lanes[tap..tap + 16]).into()
        };
        let first = &window[..19];
        let whole = || -> [u8; 16] {
            u8x16::simd_from(token, filter([0, 1, 2, 3].map(|tap| half(first, tap)))).into()
        };
        if let Some(lanes) = out.first_chunk_mut::<16>() {
            *lanes = whole();
            return;
        }
        let len = out.len();
        if len > 8 {
            let tail = len - 8;
            let second = &window[tail..tail + 19];
            let packed = filter(
                [0, 1, 2, 3].map(|tap| _mm_unpacklo_epi64(half(first, tap), half(second, tap))),
            );
            if let Some(lanes) = out.first_chunk_mut::<8>() {
                *lanes = _mm_cvtsi128_si64(packed).to_le_bytes();
            }
            if let Some(lanes) = out.last_chunk_mut::<8>() {
                *lanes = _mm_extract_epi64::<1>(packed).to_le_bytes();
            }
            return;
        }
        let bytes = whole();
        store_chunks::<u8, 16>(out, |_| bytes);
    }
);

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    #[inline]
    fn block_lines_u8_16_avx2(
        token: Avx2,
        edge_samples: &[u8; PADDED_LEN],
        edge_end: usize,
        filter: LineFilter,
        step: usize,
        mrl: usize,
        count: usize,
        out: &mut [u8],
        stride: usize,
    ) {
        use core::arch::x86_64::{
            __m128i, __m256i, _mm_set1_epi16, _mm256_adds_epi16, _mm256_castsi256_si128,
            _mm256_extracti128_si256, _mm256_maddubs_epi16, _mm256_mulhrs_epi16,
            _mm256_packus_epi16, _mm256_set_m128i, _mm256_set1_epi16, _mm256_unpackhi_epi8,
            _mm256_unpacklo_epi8,
        };
        let lead = usize::from(filter == LineFilter::Idif);
        let fidx = filter as usize;
        let round = _mm256_set1_epi16(256);
        let mut idx = mrl * step;
        let mut r = 0;
        while r + 2 <= count {
            let idx0 = idx + step;
            let idx1 = idx0 + step;
            idx = idx1;
            let f0 = ((idx0 >> 6) + lead).min(edge_end);
            let f1 = ((idx1 >> 6) + lead).min(edge_end);
            let s0 = (idx0 >> 1) & 31;
            let s1 = (idx1 >> 1) & 31;
            if s0 != 0 && s1 != 0 {
                let [p01_0, p23_0] = pack_avx2_taps(TAPS[fidx][s0]);
                let [p01_1, p23_1] = pack_avx2_taps(TAPS[fidx][s1]);
                let t01 = _mm256_set_m128i(_mm_set1_epi16(p01_1), _mm_set1_epi16(p01_0));
                let t23 = _mm256_set_m128i(_mm_set1_epi16(p23_1), _mm_set1_epi16(p23_0));
                let load_pair = |tap: usize| -> __m256i {
                    let lo: __m128i =
                        u8x16::from_slice(token, &edge_samples[f0 + tap..f0 + tap + 16]).into();
                    let hi: __m128i =
                        u8x16::from_slice(token, &edge_samples[f1 + tap..f1 + tap + 16]).into();
                    _mm256_set_m128i(hi, lo)
                };
                let (x0, x1, x2, x3) = (load_pair(0), load_pair(1), load_pair(2), load_pair(3));
                let low = _mm256_adds_epi16(
                    _mm256_maddubs_epi16(_mm256_unpacklo_epi8(x0, x1), t01),
                    _mm256_maddubs_epi16(_mm256_unpacklo_epi8(x2, x3), t23),
                );
                let high = _mm256_adds_epi16(
                    _mm256_maddubs_epi16(_mm256_unpackhi_epi8(x0, x1), t01),
                    _mm256_maddubs_epi16(_mm256_unpackhi_epi8(x2, x3), t23),
                );
                let packed = _mm256_packus_epi16(
                    _mm256_mulhrs_epi16(low, round),
                    _mm256_mulhrs_epi16(high, round),
                );
                if let Some(d0) = out
                    .get_mut(r * stride..)
                    .and_then(<[u8]>::first_chunk_mut::<16>)
                {
                    *d0 = u8x16::simd_from(token, _mm256_castsi256_si128(packed)).into();
                }
                if let Some(d1) = out
                    .get_mut((r + 1) * stride..)
                    .and_then(<[u8]>::first_chunk_mut::<16>)
                {
                    *d1 = u8x16::simd_from(token, _mm256_extracti128_si256::<1>(packed)).into();
                }
            } else {
                let pairs = [(f0, s0), (f1, s1)];
                for k in 0..2 {
                    let (f, s) = pairs[k];
                    if let Some(d) = out
                        .get_mut((r + k) * stride..)
                        .and_then(<[u8]>::first_chunk_mut::<16>)
                    {
                        if s == 0 {
                            *d = window_chunk(&edge_samples[f + 1..], 0);
                        } else {
                            let [p01, p23] = pack_avx2_taps(TAPS[fidx][s]);
                            short_line_avx2(token, &edge_samples[f..], p01, p23, d);
                        }
                    }
                }
            }
            r += 2;
        }
        if r < count {
            idx += step;
            let f = ((idx >> 6) + lead).min(edge_end);
            let s = (idx >> 1) & 31;
            if let Some(d) = out
                .get_mut(r * stride..)
                .and_then(<[u8]>::first_chunk_mut::<16>)
            {
                if s == 0 {
                    *d = window_chunk(&edge_samples[f + 1..], 0);
                } else {
                    let [p01, p23] = pack_avx2_taps(TAPS[fidx][s]);
                    short_line_avx2(token, &edge_samples[f..], p01, p23, d);
                }
            }
        }
    }
);

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    #[inline]
    fn transpose_tiles_u8_avx2(
        token: Avx2,
        width: usize,
        height: usize,
        columns: &[u8],
        output: &mut [u8],
        stride: usize,
    ) {
        use core::arch::x86_64::{
            __m128i, __m256i, _mm_cvtsi128_si64, _mm_extract_epi64, _mm_srli_si128,
            _mm256_castsi256_si128, _mm256_extracti128_si256, _mm256_set_m128i,
            _mm256_unpackhi_epi16, _mm256_unpackhi_epi32, _mm256_unpacklo_epi8,
            _mm256_unpacklo_epi16, _mm256_unpacklo_epi32,
        };
        let mut c0 = 0;
        while c0 + 8 <= width {
            let mut r0 = 0;
            while r0 + 16 <= height {
                let load_col = |c: usize| -> __m256i {
                    let at = (c0 + c) * height + r0;
                    let v: __m128i = match columns.get(at..at + 16) {
                        Some(lanes) => u8x16::from_slice(token, lanes).into(),
                        None => u8x16::splat(token, 0).into(),
                    };
                    _mm256_set_m128i(_mm_srli_si128::<8>(v), v)
                };
                let p0 = _mm256_unpacklo_epi8(load_col(0), load_col(1));
                let p1 = _mm256_unpacklo_epi8(load_col(2), load_col(3));
                let p2 = _mm256_unpacklo_epi8(load_col(4), load_col(5));
                let p3 = _mm256_unpacklo_epi8(load_col(6), load_col(7));
                let lo0 = _mm256_unpacklo_epi16(p0, p1);
                let hi0 = _mm256_unpackhi_epi16(p0, p1);
                let lo1 = _mm256_unpacklo_epi16(p2, p3);
                let hi1 = _mm256_unpackhi_epi16(p2, p3);
                let groups = [
                    _mm256_unpacklo_epi32(lo0, lo1),
                    _mm256_unpackhi_epi32(lo0, lo1),
                    _mm256_unpacklo_epi32(hi0, hi1),
                    _mm256_unpackhi_epi32(hi0, hi1),
                ];
                for g in 0..4 {
                    let lo128 = _mm256_castsi256_si128(groups[g]);
                    let hi128 = _mm256_extracti128_si256::<1>(groups[g]);
                    let rows = [
                        (r0 + 2 * g, _mm_cvtsi128_si64(lo128).to_le_bytes()),
                        (r0 + 2 * g + 1, _mm_extract_epi64::<1>(lo128).to_le_bytes()),
                        (r0 + 8 + 2 * g, _mm_cvtsi128_si64(hi128).to_le_bytes()),
                        (
                            r0 + 8 + 2 * g + 1,
                            _mm_extract_epi64::<1>(hi128).to_le_bytes(),
                        ),
                    ];
                    for &(row, bytes) in &rows {
                        if let Some(dst) = output
                            .get_mut(row * stride + c0..)
                            .and_then(<[u8]>::first_chunk_mut::<8>)
                        {
                            *dst = bytes;
                        }
                    }
                }
                r0 += 16;
            }
            c0 += 8;
        }
    }
);

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    #[inline]
    fn transpose_tiles_u16_avx2(
        token: Avx2,
        width: usize,
        height: usize,
        columns: &[u16],
        output: &mut [u16],
        stride: usize,
    ) {
        use core::arch::x86_64::{
            __m256i, _mm256_castsi256_si128, _mm256_extracti128_si256, _mm256_unpackhi_epi16,
            _mm256_unpackhi_epi32, _mm256_unpackhi_epi64, _mm256_unpacklo_epi16,
            _mm256_unpacklo_epi32, _mm256_unpacklo_epi64,
        };
        let mut c0 = 0;
        while c0 + 8 <= width {
            let mut r0 = 0;
            while r0 + 16 <= height {
                let load_col = |c: usize| -> __m256i {
                    let at = (c0 + c) * height + r0;
                    match columns.get(at..at + 16) {
                        Some(lanes) => u16x16::from_slice(token, lanes).into(),
                        None => u16x16::splat(token, 0).into(),
                    }
                };
                let z = [
                    load_col(0),
                    load_col(1),
                    load_col(2),
                    load_col(3),
                    load_col(4),
                    load_col(5),
                    load_col(6),
                    load_col(7),
                ];
                let s1 = [
                    _mm256_unpacklo_epi16(z[0], z[1]),
                    _mm256_unpackhi_epi16(z[0], z[1]),
                    _mm256_unpacklo_epi16(z[2], z[3]),
                    _mm256_unpackhi_epi16(z[2], z[3]),
                    _mm256_unpacklo_epi16(z[4], z[5]),
                    _mm256_unpackhi_epi16(z[4], z[5]),
                    _mm256_unpacklo_epi16(z[6], z[7]),
                    _mm256_unpackhi_epi16(z[6], z[7]),
                ];
                let s2 = [
                    _mm256_unpacklo_epi32(s1[0], s1[2]),
                    _mm256_unpackhi_epi32(s1[0], s1[2]),
                    _mm256_unpacklo_epi32(s1[1], s1[3]),
                    _mm256_unpackhi_epi32(s1[1], s1[3]),
                    _mm256_unpacklo_epi32(s1[4], s1[6]),
                    _mm256_unpackhi_epi32(s1[4], s1[6]),
                    _mm256_unpacklo_epi32(s1[5], s1[7]),
                    _mm256_unpackhi_epi32(s1[5], s1[7]),
                ];
                let s3 = [
                    _mm256_unpacklo_epi64(s2[0], s2[4]),
                    _mm256_unpackhi_epi64(s2[0], s2[4]),
                    _mm256_unpacklo_epi64(s2[1], s2[5]),
                    _mm256_unpackhi_epi64(s2[1], s2[5]),
                    _mm256_unpacklo_epi64(s2[2], s2[6]),
                    _mm256_unpackhi_epi64(s2[2], s2[6]),
                    _mm256_unpacklo_epi64(s2[3], s2[7]),
                    _mm256_unpackhi_epi64(s2[3], s2[7]),
                ];
                for m in 0..8 {
                    let lo: [u16; 8] =
                        u16x8::simd_from(token, _mm256_castsi256_si128(s3[m])).into();
                    let hi: [u16; 8] =
                        u16x8::simd_from(token, _mm256_extracti128_si256::<1>(s3[m])).into();
                    if let Some(dst) = output
                        .get_mut((r0 + m) * stride + c0..)
                        .and_then(<[u16]>::first_chunk_mut::<8>)
                    {
                        *dst = lo;
                    }
                    if let Some(dst) = output
                        .get_mut((r0 + 8 + m) * stride + c0..)
                        .and_then(<[u16]>::first_chunk_mut::<8>)
                    {
                        *dst = hi;
                    }
                }
                r0 += 16;
            }
            c0 += 8;
        }
    }
);

/// Prepend space for the skipped prefix of a projected row or column.
/// Each line then fills its own SIMD lanes, including the masked prefix.
const SMALL_PREFIX: usize = 16;
const SMALL_PADDED_LEN: usize = SMALL_PREFIX + 48;

struct SmallLanes<P> {
    taps: [[P; 16]; 4],
    weights: [[u16; 16]; 4],
}

fn small_padded<P: Copy + Default>(
    edge: &[P],
    front: usize,
    fill: P,
) -> Result<[P; SMALL_PADDED_LEN]> {
    let mut padded = [fill; SMALL_PADDED_LEN];
    padded[SMALL_PREFIX] = P::default();
    let front = front + SMALL_PREFIX;
    let to = padded
        .get_mut(front..front + edge.len())
        .filter(|_| front + edge.len() + 11 <= SMALL_PADDED_LEN)
        .ok_or(ReconError::ArithmeticOverflow {
            context: "small directional block edge",
        })?;
    to.copy_from_slice(edge); // splot-copy-ok: padded directional edge
    Ok(padded)
}

pub(super) fn is_small_middle(size: IntraRectBlockSize) -> bool {
    size.width() * size.height() <= 64
}

pub(super) fn write_middle_small<P: LineSample>(
    backend: SimdBackend,
    size: IntraRectBlockSize,
    angle: IntraMiddleDirectionalAngle,
    filter: LineFilter,
    mrl_index: usize,
    [left, above]: [&[P]; 2],
    (edge_front, front): (usize, i32),
    max: u16,
    output: &mut [P],
    stride: usize,
) -> Result<()> {
    let (Some(&left_last), Some(&above_last)) = (left.last(), above.last()) else {
        return Err(ReconError::ArithmeticOverflow {
            context: "middle directional angle empty edge",
        });
    };
    let edges = [
        small_padded(left, edge_front, left_last)?,
        small_padded(above, edge_front, above_last)?,
    ];
    if angle == IntraMiddleDirectionalAngle::D135 {
        copy_d135(
            backend,
            size,
            [&edges[0][SMALL_PREFIX..], &edges[1][SMALL_PREFIX..]],
            output,
            stride,
        );
        return Ok(());
    }
    let request = MiddleRequest {
        angle,
        filter,
        mrl: mrl_index as i32,
        front,
        max,
    };
    match (size.width(), size.height()) {
        (4, 4) => middle_small::<P, 4, 4>(backend, request, &edges, output, stride),
        (4, 8) => middle_small::<P, 4, 8>(backend, request, &edges, output, stride),
        (8, 4) => middle_small::<P, 8, 4>(backend, request, &edges, output, stride),
        (8, 8) => middle_small::<P, 8, 8>(backend, request, &edges, output, stride),
        (4, 16) => middle_small::<P, 4, 16>(backend, request, &edges, output, stride),
        (16, 4) => middle_small::<P, 16, 4>(backend, request, &edges, output, stride),
        _ => Err(ReconError::ArithmeticOverflow {
            context: "small middle directional block size",
        }),
    }
}

#[derive(Clone, Copy)]
struct MiddleRequest {
    angle: IntraMiddleDirectionalAngle,
    filter: LineFilter,
    mrl: i32,
    front: i32,
    max: u16,
}

#[inline]
fn put_line<P: Copy, const N: usize>(
    lanes: &mut SmallLanes<P>,
    window: &[P; 19],
    at: usize,
    taps: [u16; 4],
) {
    for (t, tap) in taps.into_iter().enumerate() {
        lanes.taps[t][at..at + N].copy_from_slice(&window[t..t + N]); // splot-copy-ok: pack one tap for SIMD
        lanes.weights[t][at..at + N].fill(tap);
    }
}

/// The left edge supplies a suffix of each column. Its first row never
/// decreases because the projection advances by a positive dx per row.
#[inline]
fn left_projection(dx: i32, dy: i32, mrl: i32) -> impl FnMut(usize) -> (usize, i32) {
    let mut first = 0;
    let mut projected = (1 + mrl) * dx;
    move |column| {
        let distance = column as i32 + 1 + mrl;
        while projected <= distance * 64 {
            first += 1;
            projected += dx;
        }
        (first, first as i32 * 64 - distance * dy)
    }
}

fn small_window<P>(edge: &[P; SMALL_PADDED_LEN], first: i32, skip: usize) -> Option<&[P; 19]> {
    usize::try_from(first)
        .ok()
        .filter(|&first| first <= SMALL_PADDED_LEN - SMALL_PREFIX - 19)
        .and_then(|first| edge.get(SMALL_PREFIX + first - skip..))
        .and_then(<[P]>::first_chunk::<19>)
}

#[inline]
fn middle_small<P: LineSample, const W: usize, const H: usize>(
    backend: SimdBackend,
    request: MiddleRequest,
    [left, above]: &[[P; SMALL_PADDED_LEN]; 2],
    output: &mut [P],
    stride: usize,
) -> Result<()> {
    let MiddleRequest {
        angle,
        filter,
        mrl,
        front,
        max,
    } = request;
    let overflow = || ReconError::ArithmeticOverflow {
        context: "middle directional angle logical edge coverage",
    };
    let branch = angle.branch();
    let (dx, dy) = (i32::from(branch.dx), i32::from(branch.dy));
    let taps = |idx: i32| {
        let shift = directional_shift(idx);
        if filter == LineFilter::Idif {
            DR_INTERP_FILTER[usize::from(shift)].map(|w| w as u16)
        } else {
            [0, 128 - 4 * shift, 4 * shift, 0]
        }
    };
    let mut left_runs = [0usize; H];
    for (row, run) in left_runs.iter_mut().enumerate() {
        let above_idx = -(row as i32 + 1 + mrl) * dx;
        *run = usize::try_from(-1 - mrl - (above_idx >> 6))
            .unwrap_or(0)
            .min(W);
    }
    let mut lanes = SmallLanes {
        taps: [[P::default(); 16]; 4],
        weights: [[0u16; 16]; 4],
    };
    splot_core::with_simd!(backend, simd => {
        let mut above_values = [u16x16::splat(simd, 0); 4];
        for group in (0..H).step_by(16 / W) {
            for (row, &run) in left_runs.iter().enumerate().skip(group).take(16 / W) {
                if run == W {
                    continue;
                }
                let above_idx = 64 * run as i32 - (row as i32 + 1 + mrl) * dx;
                let from = small_window(above, (above_idx >> 6) + front, run)
                    .ok_or_else(overflow)?;
                put_line::<P, W>(&mut lanes, from, (row - group) * W, taps(above_idx));
            }
            above_values[group * W / 16] = small_lanes(simd, &lanes, filter, max);
        }
        let left_columns = left_runs[H - 1];
        let mut project = left_projection(dx, dy, mrl);
        let mut columns = [u16x8::splat(simd, 0); 8];
        for group in (0..left_columns).step_by(16 / H) {
            for column in group..(group + 16 / H).min(left_columns) {
                let (first_row, left_idx) = project(column);
                let from = small_window(left, (left_idx >> 6) + front, first_row)
                    .ok_or_else(overflow)?;
                put_line::<P, H>(
                    &mut lanes,
                    from,
                    (column - group) * H,
                    taps(left_idx),
                );
            }
            let at = group * H / 8;
            let filtered = small_lanes(simd, &lanes, filter, max);
            (columns[at], columns[at + 1]) = simd.split_u16x16(filtered);
        }
        let rows = transpose_lanes(simd, columns, W * H / 16, W.trailing_zeros());
        let along: [u16; 16] = core::array::from_fn(|lane| (lane % W) as u16);
        for group in (0..W * H).step_by(16) {
            let runs: [u16; 16] =
                core::array::from_fn(|lane| left_runs[((group + lane) / W).min(H - 1)] as u16);
            let left = simd.combine_u16x8(rows[group / 8], rows[group / 8 + 1]);
            let pick = simd.simd_lt_u16x16(
                u16x16::load_array(simd, along),
                u16x16::load_array(simd, runs),
            );
            let chosen = simd.select_u16x16(pick, left, above_values[group / 16]);
            let mut values = [P::default(); 16];
            P::store16(simd, chosen, &mut values);
            for row in 0..16 / W {
                if let (Some(out), Some(from)) = (
                    output
                        .get_mut((group / W + row) * stride..)
                        .and_then(<[P]>::first_chunk_mut::<W>),
                    values.get(row * W..).and_then(<[P]>::first_chunk::<W>),
                ) {
                    *out = *from;
                }
            }
        }
        Ok(())
    })
}

#[inline]
fn block_lines<S: Simd, P: LineSample, const L: usize>(
    simd: S,
    #[cfg(target_arch = "x86_64")] avx2: Option<fearless_simd::Avx2>,
    backend: SimdBackend,
    edge: &PaddedEdge<P>,
    (filter, step, mrl): (LineFilter, usize, usize),
    count: usize,
    out: &mut [P],
    stride: usize,
) -> Result<()> {
    if L >= 16
        && P::try_block_lines(
            #[cfg(target_arch = "x86_64")]
            avx2,
            backend,
            edge,
            (filter, step, mrl),
            L,
            count,
            out,
            stride,
        )
    {
        return Ok(());
    }
    let line_backend = if L >= 33 {
        backend
    } else {
        backend.without_avx512()
    };
    let lead = usize::from(filter == LineFilter::Idif);
    let mut idx = mrl * step;
    for row in out.chunks_mut(stride).take(count) {
        idx += step;
        let row = row
            .first_chunk_mut::<L>()
            .ok_or(ReconError::ArithmeticOverflow {
                context: "directional line window",
            })?;
        edge.line(
            simd,
            #[cfg(target_arch = "x86_64")]
            avx2,
            line_backend,
            filter,
            ((idx >> 6) + lead).min(edge.end),
            ((idx >> 1) & 31) as u16,
            row,
        )?;
    }
    Ok(())
}

pub(super) fn write_one_sided<P: LineSample>(
    backend: SimdBackend,
    size: IntraRectBlockSize,
    branch: DirectionalAngleBranch,
    filter: LineFilter,
    edge: &PaddedEdge<P>,
    mrl_index: usize,
    output: &mut [P],
    stride: usize,
) -> Result<()> {
    let (width, height) = (size.width(), size.height());
    let (DirectionalAngleBranch::Above { derivative }
    | DirectionalAngleBranch::Left { derivative }) = branch;
    let request = (filter, usize::from(derivative), mrl_index);
    #[cfg(target_arch = "x86_64")]
    let avx2 = backend.avx2_token();
    splot_core::with_simd!(backend, simd => {
        let lines = |(len, count): (usize, usize), out: &mut [P], stride: usize| {
            macro_rules! lines {
                ($len:literal) => {
                    block_lines::<_, P, $len>(
                        simd,
                        #[cfg(target_arch = "x86_64")]
                        avx2,
                        backend,
                        edge,
                        request,
                        count,
                        out,
                        stride,
                    )
                };
            }
            match len {
                4 => lines!(4),
                8 => lines!(8),
                16 => lines!(16),
                32 => lines!(32),
                _ => lines!(64),
            }
        };
        if let DirectionalAngleBranch::Above { .. } = branch {
            return lines((width, height), output, stride);
        }
        with_columns(width * height, |columns| {
            lines((height, width), columns, height)?;
            P::transpose(simd, backend, width, height, columns, output, stride);
            Ok(())
        })
    })
}

#[inline]
fn transpose_tiles<S: Simd>(
    simd: S,
    width: usize,
    height: usize,
    columns: &[u8],
    output: &mut [u8],
    stride: usize,
) {
    splot_core::in_scope!(simd, {
        let tile_width = if width >= 8 { 8 } else { 4 };
        let tile_rows = if height >= 8 { 8 } else { 4 };
        for c0 in (0..width).step_by(tile_width) {
            for r0 in (0..height).step_by(tile_rows) {
                let column = {
                    #[inline(always)]
                    |c: usize| {
                        let at = (c0 + c) * height + r0;
                        columns
                            .get(at..at + 16)
                            .map_or(u8x16::splat(simd, 0), |lanes| {
                                u8x16::from_slice(simd, lanes)
                            })
                    }
                };
                let pairs = {
                    #[inline(always)]
                    |a: usize| {
                        simd.zip_low_u8x16(column(a), column(a + 1))
                            .bitcast::<u16x8<S>>()
                    }
                };
                let (t0, t1) = (pairs(0), pairs(2));
                let low: [u8x16<S>; 2] = [
                    simd.zip_low_u16x8(t0, t1).bitcast(),
                    simd.zip_high_u16x8(t0, t1).bitcast(),
                ];
                let mut store = {
                    #[inline(always)]
                    |row: usize, bytes: &[u8]| {
                        let start = (r0 + row) * stride + c0;
                        if let Some(out) = output.get_mut(start..start + bytes.len()) {
                            out.copy_from_slice(bytes); // splot-copy-ok: publish one transposed tile row
                        }
                    }
                };
                if tile_width == 4 {
                    for (half, rows) in low.iter().enumerate().take(tile_rows / 4) {
                        let bytes: [u8; 16] = (*rows).into();
                        for (row, samples) in bytes.as_chunks::<4>().0.iter().enumerate() {
                            store(4 * half + row, samples);
                        }
                    }
                    continue;
                }
                let (t2, t3) = (pairs(4), pairs(6));
                let high: [u8x16<S>; 2] = [
                    simd.zip_low_u16x8(t2, t3).bitcast(),
                    simd.zip_high_u16x8(t2, t3).bitcast(),
                ];
                for (half, (left, right)) in low.iter().zip(&high).enumerate().take(tile_rows / 4) {
                    let (left, right) = (left.bitcast::<u32x4<S>>(), right.bitcast::<u32x4<S>>());
                    for (pair, rows) in [
                        simd.zip_low_u32x4(left, right),
                        simd.zip_high_u32x4(left, right),
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        let bytes: [u8; 16] = rows.bitcast::<u8x16<S>>().into();
                        store(4 * half + 2 * pair, &bytes[..8]);
                        store(4 * half + 2 * pair + 1, &bytes[8..]);
                    }
                }
            }
        }
    });
}

/// Each interleave moves the leading bit of the column-major index to
/// the end. Moving all column bits leaves the samples in row-major order.
#[inline]
fn transpose_lanes<S: Simd>(
    simd: S,
    mut rows: [u16x8<S>; 8],
    half: usize,
    bits: u32,
) -> [u16x8<S>; 8] {
    for _ in 0..bits {
        let mut next = rows;
        for i in 0..half {
            next[2 * i] = simd.zip_low_u16x8(rows[i], rows[i + half]);
            next[2 * i + 1] = simd.zip_high_u16x8(rows[i], rows[i + half]);
        }
        rows = next;
    }
    rows
}

#[inline]
fn transpose_tiles_u16<S: Simd>(
    simd: S,
    width: usize,
    height: usize,
    columns: &[u16],
    output: &mut [u16],
    stride: usize,
) {
    splot_core::in_scope!(simd, {
        let tile_width = if width >= 8 { 8 } else { 4 };
        let tile_rows = if height >= 8 { 8 } else { 4 };
        for c0 in (0..width).step_by(tile_width) {
            for r0 in (0..height).step_by(tile_rows) {
                let rows: [u16x8<S>; 8] = splot_core::simd::lanes_from_fn(
                    #[inline(always)]
                    |c| {
                        let at = (c0 + c) * height + r0;
                        match columns.get(at..at + 8).filter(|_| c < tile_width) {
                            Some(lanes) => u16x8::from_slice(simd, lanes),
                            None => u16x8::splat(simd, 0),
                        }
                    },
                );
                let rows = transpose_lanes(simd, rows, 4, 3);
                for (row, values) in rows.iter().enumerate().take(tile_rows) {
                    let lanes: [u16; 8] = (*values).into();
                    let out = output.get_mut((r0 + row) * stride + c0..);
                    if tile_width == 8 {
                        if let Some(out) = out.and_then(<[u16]>::first_chunk_mut::<8>) {
                            *out = lanes;
                        }
                    } else if let (Some(out), Some(lanes)) = (
                        out.and_then(<[u16]>::first_chunk_mut::<4>),
                        lanes.first_chunk::<4>(),
                    ) {
                        *out = *lanes;
                    }
                }
            }
        }
    });
}

const COLUMN_SLACK: usize = 16;

fn with_columns<P: LineSample, R>(len: usize, write: impl FnOnce(&mut [P]) -> R) -> R {
    if len <= 256 {
        write(&mut [P::default(); 256 + COLUMN_SLACK])
    } else if len <= 1024 {
        write(&mut [P::default(); 1024 + COLUMN_SLACK])
    } else {
        write(&mut [P::default(); MAX_SIDE * MAX_SIDE + COLUMN_SLACK])
    }
}

/// For D135 the two projections lie on integer samples. The diagonal is
/// above[1] on both padded layouts, since the IDIF origin cancels the MRL.
#[inline]
fn copy_d135<P: LineSample>(
    backend: SimdBackend,
    size: IntraRectBlockSize,
    [left, above]: [&[P]; 2],
    output: &mut [P],
    stride: usize,
) {
    let (w, h) = (size.width(), size.height());
    let mut diagonal = [P::default(); 2 * MAX_SIDE];
    let (dst, _) = diagonal[..MAX_SIDE].as_chunks_mut::<16>();
    let (src, _) = left[2..].as_chunks::<16>();
    splot_core::with_simd!(backend, simd => {
        for (to, from) in dst.iter_mut().rev().zip(src).take(h.div_ceil(16)) {
            P::store16(simd, P::load16(simd, from).reverse(), to);
        }
    });
    diagonal[MAX_SIDE..MAX_SIDE + w].copy_from_slice(&above[1..=w]); // splot-copy-ok: join the two projected edges
    let windows = diagonal[MAX_SIDE + 1 - h..MAX_SIDE + w].windows(w);
    super::copy_diagonal(windows.rev(), output, stride, w);
}

fn middle_line(idx: i32, front: i32) -> Result<(usize, u16)> {
    let first =
        usize::try_from((idx >> 6) + front).map_err(|_| ReconError::ArithmeticOverflow {
            context: "middle directional angle logical edge coverage",
        })?;
    Ok((first, directional_shift(idx)))
}

pub(super) fn write_middle<P: LineSample>(
    backend: SimdBackend,
    size: IntraRectBlockSize,
    angle: IntraMiddleDirectionalAngle,
    filter: LineFilter,
    mrl_index: usize,
    [left, above]: [&PaddedEdge<P>; 2],
    front: i32,
    output: &mut [P],
    stride: usize,
) -> Result<()> {
    if angle == IntraMiddleDirectionalAngle::D135 {
        let edges = [&left.samples[..], &above.samples[..]];
        copy_d135(backend, size, edges, output, stride);
        return Ok(());
    }
    let branch = angle.branch();
    let (width, height) = (size.width(), size.height());
    #[cfg(target_arch = "x86_64")]
    let avx2 = backend.avx2_token();
    splot_core::with_simd!(backend, simd => {
        let line_backend = if width > 32 || height > 32 {
            backend
        } else {
            backend.without_avx512()
        };
        let run = |edge: &PaddedEdge<P>, (first, shift): (usize, u16), out: &mut [P]| {
            edge.line(
                simd,
                #[cfg(target_arch = "x86_64")]
                avx2,
                line_backend,
                filter,
                first,
                shift,
                out,
            )
        };
        let (dx, dy) = (i32::from(branch.dx), i32::from(branch.dy));
        let above_idx = |row: usize| -((row + 1 + mrl_index) as i32) * dx;
        let left_count = |row| {
            (-1 - mrl_index as i32 - (above_idx(row) >> 6)).clamp(0, width as i32) as usize
        };
        let left_columns = left_count(height - 1);
        if left_columns > 0 {
            with_columns(left_columns * height, |columns| {
                let mut project = left_projection(dx, dy, mrl_index as i32);
                for column in 0..left_columns {
                    let (first, index) = project(column);
                    let line = middle_line(index, front)?;
                    let start = column * height;
                    run(left, line, &mut columns[start + first..start + height])?;
                }
                let span = left_columns.next_multiple_of(width.min(8));
                P::transpose(simd, backend, span, height, columns, output, stride);
                Ok::<(), ReconError>(())
            })?;
        }
        for row in 0..height {
            let left_run = left_count(row);
            if left_run < width {
                let line = middle_line(above_idx(row) + 64 * left_run as i32, front)?;
                let start = row * stride;
                run(
                    above,
                    line,
                    &mut output[start + left_run..start + width],
                )?;
            }
        }
        Ok(())
    })
}

#[cfg(test)]
#[path = "intra_directional_lines_tests.rs"]
mod tests;
