// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The x86 group kernels of the padded § 7.20.3 chroma filter.

use core::arch::x86_64::*;

use fearless_simd::{Avx2, Simd, SimdBase, SimdInto, u8x16, u16x8, u16x16};

use super::{
    LumaSimdSource, MODE_BLEND_VERTICAL, MODE_PICK_EVEN, WIENER_NS_CHROMA_COEFF_SLOTS,
    WIENER_NS_CHROMA_COEFFS, WIENER_NS_CHROMA_TAP_RADIUS, WIENER_NS_CONFIG_UV,
    WIENER_NS_CONFIG_UV_PAIRS, WIENER_NS_PREC_BITS, five_rows,
};

#[expect(clippy::inline_always, reason = "hot AVX2 luma downsample group")]
#[inline(always)]
pub(super) fn downsample_group<S: Simd, T: LumaSimdSource + crate::ReconSample, const MODE: u8>(
    simd: S,
    top0: &[T; 16],
    top1: &[T; 16],
    bot0: &[T; 16],
    bot1: &[T; 16],
) -> Option<u16x16<S>> {
    let fearless_simd::Level::Avx2(t) = simd.level() else {
        return None;
    };
    let chunk = |r| T::u8_slice(r).and_then(<[u8]>::first_chunk::<16>);
    let v: u16x16<Avx2> =
        downsample_u8::<MODE>(t, chunk(top0)?, chunk(top1)?, chunk(bot0)?, chunk(bot1)?)
            .simd_into(t);
    Some(u16x16::load_array(simd, v.into()))
}

fearless_simd::kernel!(
    #[inline(always)]
    fn downsample_u8<const MODE: u8>(
        t: Avx2,
        top0: &[u8; 16],
        top1: &[u8; 16],
        bot0: &[u8; 16],
        bot1: &[u8; 16],
    ) -> __m256i {
        let t256 = _mm256_set_m128i(
            u8x16::load_array_ref(t, top1).into(),
            u8x16::load_array_ref(t, top0).into(),
        );
        if MODE == MODE_PICK_EVEN {
            return _mm256_and_si256(t256, _mm256_set1_epi16(0x00ff));
        }
        let b256 = _mm256_set_m128i(
            u8x16::load_array_ref(t, bot1).into(),
            u8x16::load_array_ref(t, bot0).into(),
        );
        if MODE == MODE_BLEND_VERTICAL {
            let mask = _mm256_set1_epi16(0x00ff);
            let te = _mm256_and_si256(t256, mask);
            let be = _mm256_and_si256(b256, mask);
            return _mm256_srli_epi16::<1>(_mm256_add_epi16(te, be));
        }
        let ones = _mm256_set1_epi8(1);
        let t_sum = _mm256_maddubs_epi16(t256, ones);
        let b_sum = _mm256_maddubs_epi16(b256, ones);
        _mm256_srli_epi16::<2>(_mm256_add_epi16(t_sum, b_sum))
    }
);

const R: usize = WIENER_NS_CHROMA_TAP_RADIUS;
const REACH: usize = 16 + 2 * R;

type Plane<'a, S> = &'a [&'a [S]];

pub(super) type Window<'a, S> = [&'a [S; REACH]; 2 * R + 1];

#[inline]
fn rows<'a, S>(plane: &[&'a [S]], r: usize, reach: usize) -> Option<[&'a [S]; 5]> {
    let mut rows = [&[][..]; 2 * R + 1];
    for (k, row) in rows.iter_mut().enumerate() {
        *row = plane.get(r + k)?.get(..reach)?;
    }
    Some(rows)
}

const NO_LUMA: Window<'static, u16> = [&[0; REACH]; 2 * R + 1];

#[inline]
fn group<'a, S>(rows: &[&'a [S]; 5], c: usize) -> Option<Window<'a, S>> {
    five_rows(rows, c)
}

pub(super) fn filter_block<O: super::ChromaOutputSample, S: Sample>(
    t: Avx2,
    (output, output_stride): (&mut [O], usize),
    (width, height): (usize, usize),
    (chroma, luma): (Plane<'_, S>, Plane<'_, u16>),
    pairs: &PairVectors,
    max_sample: u16,
) -> bool {
    splot_core::in_scope!(t, {
        let reach = width + 2 * R;
        let Some(last) = reach.checked_sub(REACH) else {
            return false;
        };
        let reads_luma = pairs.luma_pairs > 0;
        for r in 0..height {
            let start = r * output_stride;
            let (Some(target), Some(chroma_rows)) =
                (output.get_mut(start..start + width), rows(chroma, r, reach))
            else {
                return false;
            };
            let Some(luma_rows) = (if reads_luma {
                rows(luma, r, reach)
            } else {
                Some([&[][..]; 5])
            }) else {
                return false;
            };
            let mut c = 0;
            while c < width {
                c = c.min(last);
                let luma = if reads_luma {
                    group(&luma_rows, c)
                } else {
                    Some(NO_LUMA)
                };
                let (Some(chroma), Some(luma), Some(slot)) = (
                    group(&chroma_rows, c),
                    luma,
                    target.get_mut(c..).and_then(<[O]>::first_chunk_mut::<16>),
                ) else {
                    return false;
                };
                let values = S::filter16(t, &chroma, &luma, pairs, max_sample);
                crate::wienerns_filter::LumaSimdOutput::store16(t, values, slot);
                c += 16;
            }
        }
        true
    })
}

#[inline]
fn at<'a, S>(window: &Window<'a, S>, dy: isize, dx: isize) -> Option<&'a [S; 16]> {
    window[R.wrapping_add_signed(dy)][R.wrapping_add_signed(dx)..].first_chunk::<16>()
}

/// The tap weights by pair, with every center subtraction folded into `center`.
/// Each chroma pair subtracts its center twice and each luma tap once.
pub(super) struct PairVectors<V = __m256i> {
    pub(super) weights: [V; 9],
    pub(super) center: V,
    pub(super) luma_pairs: usize,
}

fearless_simd::kernel!(
    #[inline]
    pub(super) fn pair_vectors(
        t: Avx2,
        coeffs: &[i16; WIENER_NS_CHROMA_COEFFS],
    ) -> Option<PairVectors> {
        broadcast_pairs(t, coeffs, |word| _mm256_set1_epi32(word))
    }
);

#[inline(always)]
pub(super) fn broadcast_pairs<S: Simd, V>(
    simd: S,
    coeffs: &[i16; WIENER_NS_CHROMA_COEFFS],
    broadcast: impl Fn(i32) -> V,
) -> Option<PairVectors<V>> {
    use fearless_simd::{Bytes as _, i16x8, i32x4};
    let y = &coeffs[WIENER_NS_CHROMA_COEFF_SLOTS..];
    let dot = {
        #[inline(always)]
        |taps: &[i16; 8], weights: [i16; 8]| {
            simd.pairwise_dot_product_i16x8(
                i16x8::load_array_ref(simd, taps),
                i16x8::load_array(simd, weights),
            )
        }
    };
    let uv_total = dot(coeffs.first_chunk()?, [2, 2, 2, 2, 2, 2, 0, 0]).reduce_sum();
    let y_total = (dot(y.first_chunk()?, [1, 1, 1, 1, 0, 0, 0, 0]) + dot(y.last_chunk()?, [1; 8]))
        .reduce_sum();
    let uv_center = i16::try_from((1 << WIENER_NS_PREC_BITS) - uv_total).ok()?;
    let y_center = i16::try_from(-y_total).ok()?;
    let center = i32::from(uv_center as u16) | (i32::from(y_center) << 16);
    let packed = {
        #[inline(always)]
        |words: &[i16; 8]| -> [i32; 4] {
            i16x8::load_array_ref(simd, words)
                .bitcast::<i32x4<S>>()
                .into()
        }
    };
    let [p0, p1, p2, p3] = packed(coeffs.first_chunk()?);
    let [p4, p5, p6, p7] = packed(coeffs[8..].first_chunk()?);
    let words = [
        p0,
        p1,
        p2,
        p3,
        p4,
        p5,
        p6,
        p7,
        packed(coeffs.last_chunk()?)[3],
    ];
    Some(PairVectors {
        weights: words.map(&broadcast),
        center: broadcast(center),
        luma_pairs: if y[4..] != [0; 8] {
            6
        } else if y[..4] != [0; 4] {
            2
        } else {
            0
        },
    })
}

macro_rules! chroma_lanes {
    ($chroma:expr, $luma:expr, $pairs:expr, $max_sample:expr) => {{
        let (chroma, luma, pairs) = ($chroma, $luma, $pairs);
        let mut sums = [_mm256_set1_epi32(1 << (WIENER_NS_PREC_BITS - 1)); 2];
        let mut add = |a: __m256i, b: __m256i, weights: __m256i| {
            sums[0] = _mm256_add_epi32(
                sums[0],
                _mm256_madd_epi16(_mm256_unpacklo_epi16(a, b), weights),
            );
            sums[1] = _mm256_add_epi32(
                sums[1],
                _mm256_madd_epi16(_mm256_unpackhi_epi16(a, b), weights),
            );
        };
        add(chroma(0, 0), luma(0, 0), pairs.center);
        let both = |j: usize| {
            let (dy, dx, _) = WIENER_NS_CONFIG_UV_PAIRS[j];
            _mm256_add_epi16(chroma(dy, dx), chroma(-dy, -dx))
        };
        for (pair, &weights) in pairs.weights[..3].iter().enumerate() {
            add(both(2 * pair), both(2 * pair + 1), weights);
        }
        let tap = |j: usize| {
            let (dy, dx, _) = WIENER_NS_CONFIG_UV[j];
            luma(dy, dx)
        };
        if pairs.luma_pairs > 0 {
            for pair in 0..2 {
                add(tap(2 * pair), tap(2 * pair + 1), pairs.weights[3 + pair]);
            }
        }
        if pairs.luma_pairs > 2 {
            for pair in 2..6 {
                add(tap(2 * pair), tap(2 * pair + 1), pairs.weights[3 + pair]);
            }
        }
        _mm256_min_epu16(
            _mm256_packus_epi32(
                _mm256_srai_epi32::<{ WIENER_NS_PREC_BITS as i32 }>(sums[0]),
                _mm256_srai_epi32::<{ WIENER_NS_PREC_BITS as i32 }>(sums[1]),
            ),
            _mm256_set1_epi16($max_sample as i16),
        )
    }};
}

pub(super) type HalfWindow<'a, S> = [&'a [S; HALF_REACH]; 2 * R + 1];
const HALF_REACH: usize = 8 + 2 * R;

pub(super) const NO_HALF_LUMA: HalfWindow<'static, u16> = [&[0; HALF_REACH]; 2 * R + 1];

#[inline]
pub(super) fn half_window<'a, S>(rows: &[&'a [S]], c: usize) -> Option<HalfWindow<'a, S>> {
    five_rows(rows, c)
}

#[inline]
fn half_at<'a, S>(window: &HalfWindow<'a, S>, dy: isize, dx: isize) -> Option<&'a [S; 8]> {
    window[R.wrapping_add_signed(dy)][R.wrapping_add_signed(dx)..].first_chunk::<8>()
}

pub(super) trait Sample: Copy {
    fn words16(t: Avx2, lanes: &[Self; 16]) -> __m256i;
    fn words8x2(t: Avx2, low: &[Self; 8], high: &[Self; 8]) -> __m256i;
    fn filter16(
        t: Avx2,
        chroma: &Window<'_, Self>,
        luma: &Window<'_, u16>,
        pairs: &PairVectors,
        max_sample: u16,
    ) -> [u16; 16];
    fn filter8x2(
        t: Avx2,
        chroma: [&HalfWindow<'_, Self>; 2],
        luma: [&HalfWindow<'_, u16>; 2],
        pairs: &PairVectors,
        max_sample: u16,
    ) -> [u16; 16];
}

macro_rules! sample_kernels {
    ($sample:ty, |$t:ident, $lanes:ident| $words16:block, |$u:ident, $low:ident, $high:ident| $words8x2:block) => {
        impl Sample for $sample {
            #[inline(always)]
            fn words16(t: Avx2, lanes: &[Self; 16]) -> __m256i {
                fearless_simd::kernel!(
                    #[inline(always)]
                    fn kernel($t: Avx2, $lanes: &[$sample; 16]) -> __m256i {
                        $words16
                    }
                );
                kernel(t, lanes)
            }

            #[inline(always)]
            fn words8x2(t: Avx2, low: &[Self; 8], high: &[Self; 8]) -> __m256i {
                fearless_simd::kernel!(
                    #[inline(always)]
                    fn kernel($u: Avx2, $low: &[$sample; 8], $high: &[$sample; 8]) -> __m256i {
                        $words8x2
                    }
                );
                kernel(t, low, high)
            }

            #[inline(always)]
            fn filter16(
                t: Avx2,
                chroma: &Window<'_, Self>,
                luma: &Window<'_, u16>,
                pairs: &PairVectors,
                max_sample: u16,
            ) -> [u16; 16] {
                fearless_simd::kernel!(
                    #[inline]
                    fn kernel(
                        t: Avx2,
                        chroma: &Window<'_, $sample>,
                        luma: &Window<'_, u16>,
                        pairs: &PairVectors,
                        max_sample: u16,
                    ) -> [u16; 16] {
                        let zero = _mm256_setzero_si256();
                        let chroma = |dy, dx| {
                            at(chroma, dy, dx).map_or(zero, |lanes| <$sample>::words16(t, lanes))
                        };
                        let luma =
                            |dy, dx| at(luma, dy, dx).map_or(zero, |lanes| u16::words16(t, lanes));
                        let values = chroma_lanes!(chroma, luma, pairs, max_sample);
                        let values: u16x16<Avx2> = values.simd_into(t);
                        values.into()
                    }
                );
                kernel(t, chroma, luma, pairs, max_sample)
            }

            #[inline(always)]
            fn filter8x2(
                t: Avx2,
                chroma: [&HalfWindow<'_, Self>; 2],
                luma: [&HalfWindow<'_, u16>; 2],
                pairs: &PairVectors,
                max_sample: u16,
            ) -> [u16; 16] {
                fearless_simd::kernel!(
                    #[inline]
                    fn kernel(
                        t: Avx2,
                        chroma: [&HalfWindow<'_, $sample>; 2],
                        luma: [&HalfWindow<'_, u16>; 2],
                        pairs: &PairVectors,
                        max_sample: u16,
                    ) -> [u16; 16] {
                        let chroma =
                            |dy, dx| match (half_at(chroma[0], dy, dx), half_at(chroma[1], dy, dx))
                            {
                                (Some(low), Some(high)) => <$sample>::words8x2(t, low, high),
                                _ => _mm256_setzero_si256(),
                            };
                        let luma =
                            |dy, dx| match (half_at(luma[0], dy, dx), half_at(luma[1], dy, dx)) {
                                (Some(low), Some(high)) => u16::words8x2(t, low, high),
                                _ => _mm256_setzero_si256(),
                            };
                        let values = chroma_lanes!(chroma, luma, pairs, max_sample);
                        let values: u16x16<Avx2> = values.simd_into(t);
                        values.into()
                    }
                );
                kernel(t, chroma, luma, pairs, max_sample)
            }
        }
    };
}

sample_kernels!(
    u16,
    |t, lanes| { u16x16::load_array_ref(t, lanes).into() },
    |t, low, high| {
        _mm256_set_m128i(
            u16x8::load_array_ref(t, high).into(),
            u16x8::load_array_ref(t, low).into(),
        )
    }
);
sample_kernels!(
    u8,
    |t, lanes| { _mm256_cvtepu8_epi16(u8x16::load_array_ref(t, lanes).into()) },
    |t, low, high| {
        let _ = t;
        _mm256_cvtepu8_epi16(_mm_set_epi64x(
            i64::from_le_bytes(*high),
            i64::from_le_bytes(*low),
        ))
    }
);
