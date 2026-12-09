// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Active-bit-depth range scans and edge sums shared by the sample kernels.

use fearless_simd::{Bytes as _, Simd, SimdBase, u16x16};
use splot_core::simd::SimdBackend;

use crate::{BitDepth, PlaneId, ReconError, ReconSample, Result};

/// Source rows whose every sample `splot-recon` has checked against a bit depth, so filters that take them skip their own range scan.
#[derive(Clone, Copy, Debug)]
pub struct CheckedRows<'a, T> {
    rows: &'a [&'a [T]],
    bit_depth: BitDepth,
}

impl<'a, T: ReconSample> CheckedRows<'a, T> {
    /// Checks every sample of every row against `bit_depth` using `backend`.
    /// # Errors
    /// Returns an error when `T` cannot hold `bit_depth` samples or a sample exceeds its maximum.
    pub fn new_with(
        backend: SimdBackend,
        rows: &'a [&'a [T]],
        bit_depth: BitDepth,
    ) -> Result<Self> {
        crate::intra_dc_math::validate_sample_type::<T>(bit_depth)?;
        let max = bit_depth.max_sample();
        let mut offset = 0;
        for row in rows {
            if samples_exceed_with(backend, row, max)
                && let Some((index, value)) = row
                    .iter()
                    .map(|sample| sample.to_u16())
                    .enumerate()
                    .find(|&(_, value)| value > max)
            {
                return Err(ReconError::SampleOutOfRange {
                    plane: PlaneId::Y,
                    sample_index: offset + index,
                    value,
                    max,
                });
            }
            offset += row.len();
        }
        Ok(Self { rows, bit_depth })
    }

    /// The checked rows.
    #[must_use]
    pub const fn rows(self) -> &'a [&'a [T]] {
        self.rows
    }

    /// The bit depth the rows were checked against.
    #[must_use]
    pub const fn bit_depth(self) -> BitDepth {
        self.bit_depth
    }

    /// Rows `start..end`, still checked; `None` when the range is out of bounds.
    #[must_use]
    pub fn sub_rows(self, start: usize, end: usize) -> Option<Self> {
        Some(Self {
            rows: self.rows.get(start..end)?,
            bit_depth: self.bit_depth,
        })
    }

    pub(crate) fn for_depth(self, bit_depth: BitDepth) -> Result<&'a [&'a [T]]> {
        if self.bit_depth == bit_depth {
            Ok(self.rows)
        } else {
            Err(ReconError::InvalidParameter {
                context: "checked rows bit depth differs from the filter bit depth",
            })
        }
    }
}

#[inline]
pub(crate) fn samples_exceed<T: ReconSample>(samples: &[T], max_sample: u16) -> bool {
    max_sample < T::MAX_VALUE
        && T::u16_slice(samples).is_some_and(|samples| u16_samples_exceed(samples, max_sample))
}

#[inline]
pub(crate) fn samples_exceed_with<T: ReconSample>(
    backend: SimdBackend,
    samples: &[T],
    max_sample: u16,
) -> bool {
    max_sample < T::MAX_VALUE
        && T::u16_slice(samples)
            .is_some_and(|samples| u16_samples_exceed_with(backend, samples, max_sample))
}

#[inline]
pub(crate) fn u16_samples_exceed(samples: &[u16], max_sample: u16) -> bool {
    match crate::auto_backend() {
        Some(backend) => u16_samples_exceed_with(backend, samples, max_sample),
        None => samples.iter().any(|&sample| sample > max_sample),
    }
}

#[inline]
pub(crate) fn u16_samples_exceed_with(
    backend: SimdBackend,
    samples: &[u16],
    max_sample: u16,
) -> bool {
    splot_core::with_simd!(backend, simd => u16_peak_exceeds(simd, samples, max_sample))
}

#[inline]
fn u16_peak_exceeds<S: Simd>(simd: S, samples: &[u16], max_sample: u16) -> bool {
    let (chunks, _) = samples.as_chunks::<16>();
    let tail = samples
        .last_chunk::<16>()
        .copied()
        .unwrap_or_else(|| overlapped(samples));
    let peak = chunks
        .iter()
        .fold(u16x16::from_slice(simd, &tail), |peak, chunk| {
            peak.max(u16x16::from_slice(simd, chunk))
        });
    simd.any_true_mask16x16(peak.simd_gt(u16x16::splat(simd, max_sample)))
}

pub(crate) fn overlapped<T: Copy + Default>(samples: &[T]) -> [T; 16] {
    fn pair<T: Copy + Default, const W: usize>(samples: &[T]) -> [T; 16] {
        let mut group = [T::default(); 16];
        if let (Some(head), Some(tail)) = (samples.first_chunk::<W>(), samples.last_chunk::<W>()) {
            group[..W].copy_from_slice(head); // splot-copy-ok: gather a short sample run
            group[W..2 * W].copy_from_slice(tail); // splot-copy-ok: gather a short sample run
        }
        group
    }
    match samples.len() {
        0 => [T::default(); 16],
        1 => pair::<T, 1>(samples),
        2..=3 => pair::<T, 2>(samples),
        4..=7 => pair::<T, 4>(samples),
        _ => pair::<T, 8>(samples),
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
    debug_assert!(N <= 64);
    debug_assert!(tail.len() < N);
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

/// Samples `sum_samples_with` adds: `u8`, `u16` and non-negative `i16`, each widened to `u16` lanes.
pub trait SummedSample: Copy + Default {
    #[doc(hidden)]
    fn lanes<S: Simd>(simd: S, group: &[Self; 16]) -> u16x16<S>;
}

impl SummedSample for u8 {
    #[inline]
    fn lanes<S: Simd>(simd: S, group: &[u8; 16]) -> u16x16<S> {
        let (low, high) = simd.widen_u8x16(fearless_simd::u8x16::from_slice(simd, group));
        simd.combine_u16x8(low, high)
    }
}

impl SummedSample for u16 {
    #[inline]
    fn lanes<S: Simd>(simd: S, group: &[u16; 16]) -> u16x16<S> {
        u16x16::from_slice(simd, group)
    }
}

impl SummedSample for i16 {
    #[inline]
    fn lanes<S: Simd>(simd: S, group: &[i16; 16]) -> u16x16<S> {
        fearless_simd::i16x16::from_slice(simd, group).bitcast()
    }
}

/// The sum of `samples`, or of every second one from the first when `every_second`, in 16-lane groups using caller-selected `backend`.
pub fn sum_samples_with<T: SummedSample>(
    backend: SimdBackend,
    samples: &[T],
    every_second: bool,
) -> u32 {
    splot_core::with_simd!(backend, simd => sum_lanes(simd, samples, every_second))
}

const EVEN_LANE_MASK: [u16; 16] = [
    u16::MAX,
    0,
    u16::MAX,
    0,
    u16::MAX,
    0,
    u16::MAX,
    0,
    u16::MAX,
    0,
    u16::MAX,
    0,
    u16::MAX,
    0,
    u16::MAX,
    0,
];

#[inline]
pub(crate) fn sum_lanes<S: Simd, T: SummedSample>(
    simd: S,
    samples: &[T],
    every_second: bool,
) -> u32 {
    splot_core::in_scope!(simd, {
        let (chunks, rest) = samples.as_chunks::<16>();
        let mask = every_second.then(|| u16x16::from_slice(simd, &EVEN_LANE_MASK));
        let pair_sum = {
            #[inline(always)]
            |group: &[T; 16]| {
                let lanes = match mask {
                    Some(mask) => T::lanes(simd, group) & mask,
                    None => T::lanes(simd, group),
                };
                let (low, high) = simd.widen_u16x16(lanes);
                low + high
            }
        };
        let mut sum = chunks
            .iter()
            .fold(fearless_simd::u32x8::splat(simd, 0), |acc, group| {
                acc + pair_sum(group)
            });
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
        use crate::{BitDepth, ReconError, reconstruct_add_residual_with};
        use std::hint::black_box;

        let backend = crate::kernel_backend::selected_backend().backend();
        let depth = BitDepth::Ten;
        let max = depth.max_sample();
        for len in [7, 16, 65] {
            let mut input: Vec<u16> = (0..len).map(|i| (i as u16 * 13) & max).collect();
            let residual = vec![0; len];
            let mut output = vec![0; len];
            for (name, last) in [("at-limit", max), ("over-limit", max + 1)] {
                input[len - 1] = last;
                let invalid = input.iter().position(|&sample| sample > max);
                assert_eq!(
                    u16_samples_exceed_with(backend, &input, max),
                    invalid.is_some()
                );
                let reconstructed =
                    reconstruct_add_residual_with(backend, &input, &residual, depth, &mut output);
                if let Some(_index) = invalid {
                    assert!(matches!(
                        reconstructed,
                        Err(ReconError::SampleValueUnsupportedStorage { .. })
                    ));
                } else {
                    reconstructed.unwrap();
                    assert_eq!(output, input);
                }
                crate::kernel_timing::measure(
                    &format!("recon/sample_peak/10bit/{len}/{name}"),
                    || {
                        black_box(u16_samples_exceed_with(
                            backend,
                            black_box(&input),
                            black_box(max),
                        ));
                    },
                );
            }
        }
    }

    #[test]
    fn sums_and_peaks_match_the_scalar_walk_at_every_length() {
        for len in 0..=80usize {
            let wide: Vec<u16> = (0..len).map(|i| ((i * 7919 + 13) % 1024) as u16).collect();
            let narrow: Vec<u8> = wide.iter().map(|&v| (v >> 2) as u8).collect();
            let signed: Vec<i16> = wide.iter().map(|&v| (v * 8) as i16).collect();
            let as_u32 = |v: &[u16]| v.iter().map(|&x| u32::from(x)).collect::<Vec<_>>();
            for every_second in [false, true] {
                let step = if every_second { 2 } else { 1 };
                let want = |values: &[u32]| values.iter().step_by(step).sum::<u32>();
                assert_eq!(
                    sum_samples_with(crate::test_backend(), &wide, every_second),
                    want(&as_u32(&wide))
                );
                let n: Vec<u16> = narrow.iter().map(|&v| u16::from(v)).collect();
                assert_eq!(
                    sum_samples_with(crate::test_backend(), &narrow, every_second),
                    want(&as_u32(&n))
                );
                let q: Vec<u16> = signed.iter().map(|&v| v as u16).collect();
                assert_eq!(
                    sum_samples_with(crate::test_backend(), &signed, every_second),
                    want(&as_u32(&q))
                );
            }
            for hot in 0..len {
                let mut samples = wide.iter().map(|&v| v.min(1000)).collect::<Vec<_>>();
                assert!(!u16_samples_exceed(&samples, 1000));
                samples[hot] = 1001;
                assert!(u16_samples_exceed(&samples, 1000), "len {len} hot {hot}");
            }
        }
    }

    #[test]
    fn sums_match_scalar_oracle_on_random_and_extreme_inputs() {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next_u16 = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u16
        };
        let backend = crate::test_backend();
        for len in [0usize, 1, 7, 15, 16, 17, 31, 32, 33, 47, 48, 49, 63, 64, 65] {
            let cases: [Vec<u16>; 5] = [
                vec![0; len],
                vec![u16::MAX; len],
                (0..len)
                    .map(|i| if i & 1 == 0 { 0 } else { u16::MAX })
                    .collect(),
                (0..len)
                    .map(|i| if i & 1 == 0 { u16::MAX } else { 0 })
                    .collect(),
                (0..len).map(|_| next_u16()).collect(),
            ];
            for wide in cases {
                let narrow: Vec<u8> = wide.iter().map(|&v| (v >> 8) as u8).collect();
                let signed: Vec<i16> = wide.iter().map(|&v| (v >> 1) as i16).collect();
                for every_second in [false, true] {
                    let step = if every_second { 2 } else { 1 };
                    let want_u16: u32 = wide.iter().step_by(step).map(|&v| u32::from(v)).sum();
                    let want_u8: u32 = narrow.iter().step_by(step).map(|&v| u32::from(v)).sum();
                    let want_i16: u32 = signed
                        .iter()
                        .step_by(step)
                        .map(|&v| u32::from(v as u16))
                        .sum();
                    assert_eq!(sum_samples_with(backend, &wide, every_second), want_u16);
                    assert_eq!(sum_samples_with(backend, &narrow, every_second), want_u8);
                    assert_eq!(sum_samples_with(backend, &signed, every_second), want_i16);
                }
            }
        }
    }
}
