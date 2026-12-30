// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Active-bit-depth range scans and edge sums shared by the sample kernels.

use fearless_simd::{Bytes as _, Simd, SimdBase, SimdMask as _, u16x16};
use splot_core::simd::SimdBackend;

use crate::{BitDepth, PlaneId, ReconError, ReconSample, Result};

/// Source rows whose every sample `splot-recon` has checked against a bit depth, so filters that take them skip their own range scan.
#[derive(Clone, Copy, Debug)]
pub struct CheckedRows<'a, T> {
    rows: &'a [&'a [T]],
    bit_depth: BitDepth,
}

impl<'a, T: ReconSample> CheckedRows<'a, T> {
    crate::pub_getters! {
        "Checks every sample of every row against `bit_depth` using `backend`.\n# Errors\nReturns an error when `T` cannot hold `bit_depth` samples or a sample exceeds its maximum."
        fn new_with(backend: SimdBackend, rows: &'a [&'a [T]], bit_depth: BitDepth) -> Result<Self> => {
            crate::intra_dc_math::validate_sample_type::<T>(bit_depth)?;
            let max = bit_depth.max_sample();
            if T::MAX_VALUE > max {
                let (mut offset, mut prev) = (0, None);
                for row in rows {
                    let key = (row.as_ptr(), row.len());
                    if prev != Some(key) {
                        check_samples_with(backend, row, max, PlaneId::Y, |i| offset + i)?;
                        prev = Some(key);
                    }
                    offset += row.len();
                }
            }
            Ok(Self { rows, bit_depth })
        };
        "The checked rows." #[must_use] const fn rows(self) -> &'a [&'a [T]] => self.rows;
        "Rows `start..end`, still checked; `None` when out of bounds."
        #[must_use] fn sub_rows(self, start: usize, end: usize) -> Option<Self> => Some(Self { rows: self.rows.get(start..end)?, bit_depth: self.bit_depth });
    }
    pub(crate) fn for_depth(self, bit_depth: BitDepth) -> Result<&'a [&'a [T]]> {
        (self.bit_depth == bit_depth)
            .then_some(self.rows)
            .ok_or(crate::error::param_err(
                "checked rows bit depth differs from the filter bit depth",
            ))
    }
}

#[inline]
pub(crate) fn check_samples_with<T: ReconSample>(
    backend: SimdBackend,
    samples: &[T],
    max: u16,
    plane: PlaneId,
    index: impl FnOnce(usize) -> usize,
) -> Result<()> {
    if let Some((at, value)) = first_excess_with(backend, samples, max) {
        return Err(ReconError::SampleOutOfRange {
            plane,
            sample_index: index(at),
            value,
            max,
        });
    }
    Ok(())
}
#[inline]
fn first_excess_with<T: ReconSample>(
    backend: SimdBackend,
    samples: &[T],
    max: u16,
) -> Option<(usize, u16)> {
    if max >= T::MAX_VALUE {
        return None;
    }
    if let [value] = samples {
        let v = value.to_u16();
        return (v > max).then_some((0, v));
    }
    if let Some(words) = T::u16_slice(samples)
        && !u16_samples_exceed_with(backend, words, max)
    {
        return None;
    }
    locate_excess(backend, samples, max)
}

#[cold]
fn locate_excess<T: ReconSample>(
    backend: SimdBackend,
    samples: &[T],
    max: u16,
) -> Option<(usize, u16)> {
    splot_core::with_simd!(backend, simd => {
        let (groups, tail) = samples.as_chunks::<16>();
        let last = zero_padded_group(tail);
        for (i, group) in groups.iter().chain([&last]).enumerate() {
            let mask = T::lanes(simd, group).simd_gt(u16x16::splat(simd, max)).to_bitmask();
            if mask != 0 {
                let idx = i * 16 + mask.trailing_zeros() as usize;
                return Some((idx, samples[idx].to_u16()));
            }
        }
        None
    })
}
#[inline]
fn u16_samples_exceed_with(backend: SimdBackend, samples: &[u16], max: u16) -> bool {
    #[cfg(target_arch = "x86_64")]
    if samples.len() >= 32
        && let Some(v4) = backend.avx512_v4()
    {
        return crate::avx512_v4::sample_peak_u16(v4, samples, max);
    }
    splot_core::with_simd!(backend, simd => u16_peak_exceeds(simd, samples, max))
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn u16_peak_exceeds_v4(samples: &[u16], max: u16) -> bool {
    use core::arch::x86_64::{_mm512_cmpgt_epu16_mask, _mm512_max_epu16, _mm512_set1_epi16};
    let Some(tail) = samples.last_chunk::<32>() else {
        return false;
    };
    let chunks = samples[..samples.len() - 1].as_chunks::<32>().0;
    let mut peak = crate::avx512_v4::load_u16x32(tail);
    for i in 0..chunks.len() {
        peak = _mm512_max_epu16(peak, crate::avx512_v4::load_u16x32(&chunks[i]));
    }
    _mm512_cmpgt_epu16_mask(peak, _mm512_set1_epi16(max as i16)) != 0
}

#[inline]
fn u16_peak_exceeds<S: Simd>(simd: S, samples: &[u16], max: u16) -> bool {
    let tail = samples
        .last_chunk::<16>()
        .copied()
        .unwrap_or_else(|| overlapped(samples));
    let chunks = samples[..samples.len().saturating_sub(1)]
        .as_chunks::<16>()
        .0;
    let peak = chunks.iter().fold(u16x16::from_slice(simd, &tail), |p, c| {
        p.max(u16x16::from_slice(simd, c))
    });
    if cfg!(target_arch = "aarch64") {
        return simd.reduce_max_u16x16(peak) > max;
    }
    simd.any_true_mask16x16(peak.simd_gt(u16x16::splat(simd, max)))
}

#[inline]
fn load_ends<T: Copy + Default, const N: usize>(samples: &[T]) -> [T; 16] {
    let mut group = [T::default(); 16];
    if let (Some(head), Some(tail)) = (samples.first_chunk::<N>(), samples.last_chunk::<N>()) {
        group[..N].copy_from_slice(head); // splot-copy-ok: gather a short sample run
        group[N..2 * N].copy_from_slice(tail); // splot-copy-ok: gather a short sample run
    }
    group
}

/// Run a pointwise 16-lane operation on the ends of three equally short rows.
/// Overlapping lanes see the original inputs before either end is published.
#[inline(always)]
pub(crate) fn map_tail<T: Copy + Default, A: Copy + Default>(
    dst: &mut [T],
    fg: &[T],
    w: &[A],
    f: impl FnOnce(&mut [T; 16], &[T; 16], &[A; 16]),
) {
    #[inline(always)]
    fn apply<const N: usize, T: Copy + Default, A: Copy + Default>(
        dst: &mut [T],
        fg: &[T],
        w: &[A],
        f: impl FnOnce(&mut [T; 16], &[T; 16], &[A; 16]),
    ) {
        let mut out = load_ends::<_, N>(dst);
        f(&mut out, &load_ends::<_, N>(fg), &load_ends::<_, N>(w));
        let end = dst.len() - N;
        dst[..N].copy_from_slice(&out[..N]); // splot-copy-ok: publish the start of a short sample run
        dst[end..].copy_from_slice(&out[N..2 * N]); // splot-copy-ok: publish the end of a short sample run
    }
    debug_assert!(dst.len() < 16 && dst.len() == fg.len() && dst.len() == w.len());
    match dst.len() {
        0 => {}
        1 => apply::<1, _, _>(dst, fg, w, f),
        2..=3 => apply::<2, _, _>(dst, fg, w, f),
        4..=8 => apply::<4, _, _>(dst, fg, w, f),
        _ => apply::<8, _, _>(dst, fg, w, f),
    }
}

fn overlapped<T: Copy + Default>(samples: &[T]) -> [T; 16] {
    match samples.len() {
        0 => [T::default(); 16],
        1 => load_ends::<T, 1>(samples),
        2..=3 => load_ends::<T, 2>(samples),
        4..=7 => load_ends::<T, 4>(samples),
        _ => load_ends::<T, 8>(samples),
    }
}

#[inline(always)]
pub(crate) fn zero_padded_group<T: Copy + Default, const N: usize>(tail: &[T]) -> [T; N] {
    #[inline]
    fn cover<T: Copy, const W: usize, const N: usize>(lanes: &mut [T; N], tail: &[T]) {
        if let (Some(head), Some(last)) = (tail.first_chunk::<W>(), tail.last_chunk::<W>()) {
            let len = tail.len();
            lanes[len - W..len].copy_from_slice(last); // splot-copy-ok: the end of the padded group
            lanes[..W].copy_from_slice(head); // splot-copy-ok: the start of the padded group
        }
    }
    debug_assert!(N <= 64 && tail.len() < N);
    let mut lanes = [T::default(); N];
    match tail.len() {
        1 => cover::<T, 1, N>(&mut lanes, tail),
        2..=3 => cover::<T, 2, N>(&mut lanes, tail),
        4..=7 => cover::<T, 4, N>(&mut lanes, tail),
        8..=15 if N > 8 => cover::<T, 8, N>(&mut lanes, tail),
        16..=31 if N > 16 => cover::<T, 16, N>(&mut lanes, tail),
        32..=63 if N > 32 => cover::<T, 32, N>(&mut lanes, tail),
        _ => {}
    }
    lanes
}

/// Samples `sum_samples_with` adds: `u8`, `u16` and non-negative `i16`, widened to `u16` lanes.
pub trait SummedSample: Copy + Default {
    #[doc(hidden)]
    fn lanes<S: Simd>(simd: S, group: &[Self; 16]) -> u16x16<S>;

    #[doc(hidden)]
    #[inline]
    fn as_u8_slice(_samples: &[Self]) -> Option<&[u8]> {
        None
    }

    #[cfg(target_arch = "aarch64")]
    #[doc(hidden)]
    #[inline]
    fn as_u16_slice(_samples: &[Self]) -> Option<&[u16]> {
        None
    }

    #[cfg(target_arch = "aarch64")]
    #[doc(hidden)]
    #[inline]
    fn as_i16_slice(_samples: &[Self]) -> Option<&[i16]> {
        None
    }
}

impl SummedSample for u8 {
    #[inline]
    fn lanes<S: Simd>(simd: S, group: &[u8; 16]) -> u16x16<S> {
        let (lo, hi) = simd.widen_u8x16(fearless_simd::u8x16::from_slice(simd, group));
        simd.combine_u16x8(lo, hi)
    }

    #[inline]
    fn as_u8_slice(samples: &[Self]) -> Option<&[u8]> {
        Some(samples)
    }
}
impl SummedSample for u16 {
    #[inline]
    fn lanes<S: Simd>(simd: S, group: &[u16; 16]) -> u16x16<S> {
        u16x16::from_slice(simd, group)
    }

    #[cfg(target_arch = "aarch64")]
    #[inline]
    fn as_u16_slice(samples: &[Self]) -> Option<&[u16]> {
        Some(samples)
    }
}
impl SummedSample for i16 {
    #[inline]
    fn lanes<S: Simd>(simd: S, group: &[i16; 16]) -> u16x16<S> {
        fearless_simd::i16x16::from_slice(simd, group).bitcast()
    }

    #[cfg(target_arch = "aarch64")]
    #[inline]
    fn as_i16_slice(samples: &[Self]) -> Option<&[i16]> {
        Some(samples)
    }
}

/// The sum of `samples`, or of every second one when `every_second`, in 16-lane groups using `backend`.
pub fn sum_samples_with<T: SummedSample>(
    backend: SimdBackend,
    samples: &[T],
    every_second: bool,
) -> u32 {
    splot_core::with_simd!(backend, simd => sum_lanes(simd, samples, every_second))
}

const EVEN_LANE_MASK: [u16; 16] = [
    0xFFFF, 0, 0xFFFF, 0, 0xFFFF, 0, 0xFFFF, 0, 0xFFFF, 0, 0xFFFF, 0, 0xFFFF, 0, 0xFFFF, 0,
];

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    /// Sums unsigned bytes with `vpsadbw`, optionally zeroing odd byte indices.
    #[inline]
    fn sum_bytes_avx2(t: Avx2, samples: &[u8], every_second: bool) -> u32 {
        use core::arch::x86_64::{
            __m128i, __m256i, _mm_add_epi64, _mm_and_si128, _mm_cvtsi128_si64, _mm_sad_epu8,
            _mm_set1_epi16, _mm_setzero_si128, _mm_unpackhi_epi64, _mm256_add_epi64,
            _mm256_and_si256, _mm256_castsi256_si128, _mm256_extracti128_si256, _mm256_sad_epu8,
            _mm256_set1_epi16, _mm256_setzero_si256,
        };
        let zero = _mm256_setzero_si256();
        let mask = _mm256_set1_epi16(0x00FF);
        let mut acc = zero;
        let (chunks, rest) = samples.as_chunks::<32>();
        if every_second {
            for i in 0..chunks.len() {
                let v: __m256i = fearless_simd::u8x32::from_slice(t, &chunks[i]).into();
                acc = _mm256_add_epi64(acc, _mm256_sad_epu8(_mm256_and_si256(v, mask), zero));
            }
        } else {
            for i in 0..chunks.len() {
                let v: __m256i = fearless_simd::u8x32::from_slice(t, &chunks[i]).into();
                acc = _mm256_add_epi64(acc, _mm256_sad_epu8(v, zero));
            }
        }
        let mut acc128 = _mm_add_epi64(
            _mm256_castsi256_si128(acc),
            _mm256_extracti128_si256::<1>(acc),
        );
        let zero128 = _mm_setzero_si128();
        let mask128 = _mm_set1_epi16(0x00FF);
        let (c16, rem) = rest.as_chunks::<16>();
        if let Some(chunk) = c16.first() {
            let mut v: __m128i = fearless_simd::u8x16::from_slice(t, chunk).into();
            if every_second {
                v = _mm_and_si128(v, mask128);
            }
            acc128 = _mm_add_epi64(acc128, _mm_sad_epu8(v, zero128));
        }
        if !rem.is_empty() {
            let p = zero_padded_group::<u8, 16>(rem);
            let mut v: __m128i = fearless_simd::u8x16::from_slice(t, &p).into();
            if every_second {
                v = _mm_and_si128(v, mask128);
            }
            acc128 = _mm_add_epi64(acc128, _mm_sad_epu8(v, zero128));
        }
        let hi = _mm_unpackhi_epi64(acc128, acc128);
        _mm_cvtsi128_si64(_mm_add_epi64(acc128, hi)) as u32
    }
);

#[cfg(target_arch = "aarch64")]
fearless_simd::kernel!(
    /// Sums unsigned bytes with NEON pairwise widening adds, optionally masking odd byte indices.
    #[inline]
    fn sum_bytes_neon(t: Neon, samples: &[u8], every_second: bool) -> u32 {
        use core::arch::aarch64::{
            vaddlvq_u8, vaddq_u16, vaddvq_u16, vaddvq_u32, vandq_u16, vdupq_n_u16, vdupq_n_u32,
            vpadalq_u8, vpadalq_u16, vreinterpretq_u16_u8,
        };
        let mut total = vdupq_n_u32(0);
        let (chunks32, rest) = samples.as_chunks::<32>();
        if every_second {
            let mask = vdupq_n_u16(0x00ff);
            for block in chunks32.chunks(255) {
                let (mut a0, mut a1) = (vdupq_n_u16(0), vdupq_n_u16(0));
                for c in block {
                    let (lo, hi) = c.split_at(16);
                    let v0 = vreinterpretq_u16_u8(fearless_simd::u8x16::from_slice(t, lo).into());
                    let v1 = vreinterpretq_u16_u8(fearless_simd::u8x16::from_slice(t, hi).into());
                    a0 = vaddq_u16(a0, vandq_u16(v0, mask));
                    a1 = vaddq_u16(a1, vandq_u16(v1, mask));
                }
                total = vpadalq_u16(vpadalq_u16(total, a0), a1);
            }
            let (c16, rem) = rest.as_chunks::<16>();
            let mut tail_sum = vaddvq_u32(total);
            if let Some(c) = c16.first() {
                let v = vreinterpretq_u16_u8(fearless_simd::u8x16::from_slice(t, c).into());
                tail_sum += u32::from(vaddvq_u16(vandq_u16(v, mask)));
            }
            if !rem.is_empty() {
                let p = zero_padded_group::<u8, 16>(rem);
                let v = vreinterpretq_u16_u8(fearless_simd::u8x16::from_slice(t, &p).into());
                tail_sum += u32::from(vaddvq_u16(vandq_u16(v, mask)));
            }
            return tail_sum;
        }
        for block in chunks32.chunks(127) {
            let (mut a0, mut a1) = (vdupq_n_u16(0), vdupq_n_u16(0));
            for c in block {
                let (lo, hi) = c.split_at(16);
                a0 = vpadalq_u8(a0, fearless_simd::u8x16::from_slice(t, lo).into());
                a1 = vpadalq_u8(a1, fearless_simd::u8x16::from_slice(t, hi).into());
            }
            total = vpadalq_u16(vpadalq_u16(total, a0), a1);
        }
        let (c16, rem) = rest.as_chunks::<16>();
        let mut tail_sum = vaddvq_u32(total);
        if let Some(c) = c16.first() {
            tail_sum += u32::from(vaddlvq_u8(fearless_simd::u8x16::from_slice(t, c).into()));
        }
        if !rem.is_empty() {
            let p = zero_padded_group::<u8, 16>(rem);
            tail_sum += u32::from(vaddlvq_u8(fearless_simd::u8x16::from_slice(t, &p).into()));
        }
        tail_sum
    }
);

#[cfg(target_arch = "aarch64")]
#[inline]
#[target_feature(enable = "neon")]
fn sum_words_neon<T: Copy + Default>(
    t: fearless_simd::Neon,
    samples: &[T],
    every_second: bool,
    load8: impl Fn(fearless_simd::Neon, &[T; 8]) -> core::arch::aarch64::uint16x8_t,
) -> u32 {
    use core::arch::aarch64::{
        vaddq_u32, vaddvq_u32, vandq_u32, vdupq_n_u32, vpadalq_u16, vreinterpretq_u32_u16,
    };
    let (mut a0, mut a1) = (vdupq_n_u32(0), vdupq_n_u32(0));
    let (chunks16, rest) = samples.as_chunks::<16>();
    if every_second {
        let mask = vdupq_n_u32(0xffff);
        for c in chunks16 {
            let (lo, hi) = c.as_chunks::<8>().0.split_at(1);
            a0 = vaddq_u32(a0, vandq_u32(vreinterpretq_u32_u16(load8(t, &lo[0])), mask));
            a1 = vaddq_u32(a1, vandq_u32(vreinterpretq_u32_u16(load8(t, &hi[0])), mask));
        }
        let (c8, rem) = rest.as_chunks::<8>();
        if let Some(c) = c8.first() {
            a0 = vaddq_u32(a0, vandq_u32(vreinterpretq_u32_u16(load8(t, c)), mask));
        }
        if !rem.is_empty() {
            let p = zero_padded_group::<T, 8>(rem);
            a1 = vaddq_u32(a1, vandq_u32(vreinterpretq_u32_u16(load8(t, &p)), mask));
        }
    } else {
        for c in chunks16 {
            let (lo, hi) = c.as_chunks::<8>().0.split_at(1);
            a0 = vpadalq_u16(a0, load8(t, &lo[0]));
            a1 = vpadalq_u16(a1, load8(t, &hi[0]));
        }
        let (c8, rem) = rest.as_chunks::<8>();
        if let Some(c) = c8.first() {
            a0 = vpadalq_u16(a0, load8(t, c));
        }
        if !rem.is_empty() {
            let p = zero_padded_group::<T, 8>(rem);
            a1 = vpadalq_u16(a1, load8(t, &p));
        }
    }
    vaddvq_u32(vaddq_u32(a0, a1))
}

#[cfg(target_arch = "aarch64")]
fearless_simd::kernel!(
    #[inline]
    fn sum_u16_neon(t: Neon, samples: &[u16], every_second: bool) -> u32 {
        sum_words_neon(t, samples, every_second, |tok, g| {
            fearless_simd::u16x8::load_array_ref(tok, g).into()
        })
    }
);

#[cfg(target_arch = "aarch64")]
fearless_simd::kernel!(
    #[inline]
    fn sum_i16_neon(t: Neon, samples: &[i16], every_second: bool) -> u32 {
        sum_words_neon(t, samples, every_second, |tok, g| {
            fearless_simd::i16x8::load_array_ref(tok, g)
                .bitcast::<fearless_simd::u16x8<_>>()
                .into()
        })
    }
);

#[inline]
pub(crate) fn sum_lanes<S: Simd, T: SummedSample>(
    simd: S,
    samples: &[T],
    every_second: bool,
) -> u32 {
    #[cfg(target_arch = "x86_64")]
    if let Some(bytes) = T::as_u8_slice(samples)
        && let Some(t) = simd.level().as_avx2()
    {
        return sum_bytes_avx2(t, bytes, every_second);
    }
    #[cfg(target_arch = "aarch64")]
    if let Some(t) = simd.level().as_neon() {
        if let Some(bytes) = T::as_u8_slice(samples) {
            return sum_bytes_neon(t, bytes, every_second);
        }
        if let Some(words) = T::as_u16_slice(samples) {
            return sum_u16_neon(t, words, every_second);
        }
        if let Some(words) = T::as_i16_slice(samples) {
            return sum_i16_neon(t, words, every_second);
        }
    }
    splot_core::in_scope!(simd, {
        let (chunks, rest) = samples.as_chunks::<16>();
        let mask = every_second.then(|| u16x16::from_slice(simd, &EVEN_LANE_MASK));
        let pair_sum = {
            #[inline(always)]
            |group: &[T; 16]| {
                let lanes = T::lanes(simd, group);
                #[cfg(target_arch = "x86_64")]
                if size_of::<T>() == 2
                    && let Some(t) = simd.level().as_avx2()
                {
                    use core::arch::x86_64::*;
                    use fearless_simd::SimdInto;
                    fearless_simd::kernel!(
                        /// Each dword holds an even word below an odd word. Preserve the full unsigned range.
                        #[inline]
                        fn sum_words(_t: Avx2, words: __m256i, every_second: bool) -> __m256i {
                            let even = _mm256_and_si256(words, _mm256_set1_epi32(0xffff));
                            if every_second {
                                even
                            } else {
                                _mm256_add_epi32(even, _mm256_srli_epi32::<16>(words))
                            }
                        }
                    );
                    return sum_words(t, lanes.into(), every_second).simd_into(simd);
                }
                let lanes = mask.map_or(lanes, |m| lanes & m);
                if cfg!(target_arch = "aarch64") {
                    simd.pairwise_widening_add_u16x16(lanes)
                } else {
                    let (lo, hi) = simd.widen_u16x16(lanes);
                    lo + hi
                }
            }
        };
        let zero = fearless_simd::u32x8::splat(simd, 0);
        let mut sum = chunks.iter().fold(zero, |acc, g| acc + pair_sum(g));
        if !rest.is_empty() {
            let tail = pair_sum(&zero_padded_group::<T, 16>(rest));
            sum = if chunks.is_empty() { tail } else { sum + tail };
        }
        simd.reduce_sum_u32x8(sum)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "isolated kernel timing"]
    fn kernel_timing_sample_peak() {
        use std::hint::black_box;

        use crate::kernel_timing::{
            Fixture, KernelSource, checked_case, fingerprint, selected_case,
        };

        let (policy, host) = crate::kernel_backend::policy_and_backend();
        let backend = host.without_avx512();
        let depth = crate::BitDepth::Ten;
        let max = depth.max_sample();
        for len in [7, 16, 65] {
            for (name, index, changed) in [
                ("at-limit", len - 1, max),
                ("over-limit", len - 1, max + 1),
                ("early-over-limit", 0, max + 1),
            ] {
                let label = format!("recon/sample_peak/10bit/{len}/{name}");
                if !selected_case(&label) {
                    continue;
                }
                let mut input: Vec<u16> = (0..len).map(|i| (i as u16 * 13) & max).collect();
                input[index] = changed;
                let descriptor = format!(
                    r#"{{"version":1,"parity":true,"bit_depth":10,"samples":{len},"pixels_per_call":{len},"maximum":{max},"changed_index":{index},"changed_sample":{changed}}}"#
                );
                let implementation = format!("sample.peak.words.{}", backend.kind().as_str());
                let fixture = Fixture {
                    workload_id: &label,
                    descriptor: &descriptor,
                    input_fingerprint: fingerprint(
                        input.iter().flat_map(|sample| sample.to_le_bytes()),
                    ),
                    requested_policy: policy.as_str(),
                    resolved_backend: host.name(),
                    implementation: &implementation,
                    source: KernelSource::generic(host.without_avx512().kind().as_str()),
                    production_dispatch: true,
                };
                checked_case(
                    &label,
                    &fixture,
                    &mut (),
                    |()| u16_samples_exceed_with(backend, black_box(&input), black_box(max)),
                    |(), invalid| assert_eq!(invalid, input.iter().any(|&sample| sample > max)),
                );
            }
        }
    }

    #[test]
    #[ignore = "isolated kernel timing"]
    fn kernel_timing_sample_sums() {
        use crate::kernel_timing::{
            Fixture, KernelSource, checked_case, fingerprint, selected_case,
        };
        use std::hint::black_box;

        fn sample_sum<T: SummedSample>(samples: &[T], name: &str, values: &[i32]) {
            let (policy, host) = crate::kernel_backend::policy_and_backend();
            for every_second in [false, true] {
                let mode = if every_second { "every-second" } else { "all" };
                let len = samples.len();
                let label = format!("recon/sample_sum/{name}/{len}/{mode}");
                if !selected_case(&label) {
                    continue;
                }
                let implementation = format!(
                    "sample.sum.{name}.{}",
                    host.without_avx512().kind().as_str()
                );
                let descriptor = format!(
                    r#"{{"version":1,"parity":true,"sample_type":"{name}","samples":{len},"pixels_per_call":{len},"every_second":{every_second}}}"#
                );
                let fixture = Fixture {
                    workload_id: &label,
                    descriptor: &descriptor,
                    input_fingerprint: fingerprint(
                        values.iter().flat_map(|sample| sample.to_le_bytes()),
                    ),
                    requested_policy: policy.as_str(),
                    resolved_backend: host.name(),
                    implementation: &implementation,
                    source: match host.without_avx512().kind().as_str() {
                        "avx2" if size_of::<T>() == 2 => KernelSource::NativeSimd("avx2"),
                        isa => KernelSource::generic(isa),
                    },
                    production_dispatch: true,
                };
                checked_case(
                    &label,
                    &fixture,
                    &mut (),
                    |()| sum_samples_with(host.without_avx512(), black_box(samples), every_second),
                    |(), got| {
                        let want: u32 = values
                            .iter()
                            .step_by(1 + usize::from(every_second))
                            .map(|&v| u32::try_from(v).unwrap())
                            .sum();
                        assert_eq!(got, want);
                    },
                );
            }
        }

        for len in [17, 1919] {
            let words: Vec<u16> = (0..len).map(|i| ((i * 193 + 37) & 1023) as u16).collect();
            let signed: Vec<i16> = words.iter().map(|&v| v as i16).collect();
            let bytes: Vec<u8> = words.iter().map(|&v| v as u8).collect();
            sample_sum(
                &words,
                "u16",
                &words.iter().copied().map(i32::from).collect::<Vec<_>>(),
            );
            sample_sum(
                &signed,
                "i16",
                &signed.iter().copied().map(i32::from).collect::<Vec<_>>(),
            );
            sample_sum(
                &bytes,
                "u8",
                &bytes.iter().copied().map(i32::from).collect::<Vec<_>>(),
            );
        }
    }

    #[test]
    #[ignore = "isolated kernel timing"]
    fn kernel_timing_checked_rows() {
        use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
        use std::hint::black_box;

        const WIDTH: usize = 65;
        const STRIDE: usize = WIDTH + 7;
        let (policy, host) = crate::kernel_backend::policy_and_backend();
        let depth = crate::BitDepth::Ten;
        let max = depth.max_sample();
        for (case, invalid) in [
            ("valid", None),
            ("early-error", Some(0)),
            ("late-error", Some(2)),
        ] {
            let mut input = [[max + 1; STRIDE]; 3];
            for (row, samples) in input.iter_mut().enumerate() {
                for (col, value) in samples[..WIDTH].iter_mut().enumerate() {
                    *value = ((17 * row + 13 * col) as u16) & max;
                }
            }
            if let Some(row) = invalid {
                input[row][WIDTH - 1] = max + 1;
            }
            let rows = [&input[0][..WIDTH], &input[1][..WIDTH], &input[2][..WIDTH]];
            let label = format!("recon/checked_rows/10bit/{WIDTH}x3/{case}");
            let implementation = format!(
                "sample.checked-rows.{}.{}",
                if invalid.is_some() {
                    "report-index"
                } else {
                    "valid"
                },
                host.without_avx512().kind()
            );
            let descriptor = format!(
                r#"{{"version":1,"parity":true,"bit_depth":10,"shape":[{WIDTH},3],"source_stride":{STRIDE},"padding_sample":{},"case":"{case}"}}"#,
                max + 1
            );
            let fixture = Fixture {
                workload_id: &label,
                descriptor: &descriptor,
                input_fingerprint: fingerprint(
                    input.iter().flatten().flat_map(|x| x.to_le_bytes()),
                ),
                requested_policy: policy.as_str(),
                resolved_backend: host.name(),
                implementation: &implementation,
                source: if invalid.is_some() {
                    KernelSource::Composite
                } else {
                    KernelSource::generic(host.without_avx512().kind().as_str())
                },
                production_dispatch: true,
            };
            checked_case(
                &label,
                &fixture,
                &mut (),
                |()| CheckedRows::new_with(host.without_avx512(), black_box(&rows), depth),
                |(), got| {
                    let first_invalid = rows
                        .iter()
                        .flat_map(|row| row.iter())
                        .position(|&x| x > max);
                    if let Some(index) = first_invalid {
                        assert!(matches!(
                            got,
                            Err(ReconError::SampleOutOfRange { sample_index, value, max: limit, .. })
                                if sample_index == index && value == max + 1 && limit == max
                        ));
                    } else {
                        assert_eq!(got.unwrap().rows(), rows);
                    }
                },
            );
        }
    }

    #[test]
    fn sums_and_peaks_match_scalar_oracle_across_lengths_and_extremes() {
        let backend = crate::test_backend();
        let backends: Vec<_> = crate::wide_kernels::test_support::host_backends().collect();
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next_u16 = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u16
        };
        let lengths = (0usize..=65).chain([
            95, 96, 97, 127, 128, 129, 131, 383, 384, 385, 416, 449, 767, 768, 769, 833, 834,
        ]);
        for len in lengths {
            let cases = [
                vec![0u16; len],
                vec![u16::MAX; len],
                [0, u16::MAX].into_iter().cycle().take(len).collect(),
                [u16::MAX, 0].into_iter().cycle().take(len).collect(),
                (0..len).map(|_| next_u16()).collect(),
            ];
            for wide in &cases {
                let narrow: Vec<u8> = wide.iter().map(|&v| (v >> 8) as u8).collect();
                let signed: Vec<i16> = wide.iter().map(|&v| (v >> 1) as i16).collect();
                for every_second in [false, true] {
                    let step = 1 + usize::from(every_second);
                    let sum = |it: Vec<u32>| it.into_iter().step_by(step).sum::<u32>();
                    assert_eq!(
                        sum_samples_with(backend, wide, every_second),
                        sum(wide.iter().map(|&v| u32::from(v)).collect())
                    );
                    assert_eq!(
                        sum_samples_with(backend, &narrow, every_second),
                        sum(narrow.iter().map(|&v| u32::from(v)).collect())
                    );
                    assert_eq!(
                        sum_samples_with(backend, &signed, every_second),
                        sum(signed.iter().map(|&v| u32::from(v as u16)).collect())
                    );
                }
            }
            for &backend in &backends {
                let check = |v: &[u16]| {
                    let want = v.iter().copied().enumerate().find(|&(_, x)| x > 1000);
                    assert_eq!(first_excess_with(backend, v, 1000), want);
                };
                cases.iter().map(Vec::as_slice).for_each(check);
                if len <= 65 || len == 129 {
                    let mut v: Vec<_> = cases[4].iter().map(|&x| x % 1001).collect();
                    check(&v);
                    for hot in 0..len {
                        v[hot] = 1001;
                        check(&v);
                        v[hot] = cases[4][hot] % 1001;
                    }
                }
            }
        }
    }
}
