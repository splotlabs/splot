// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Shared DC intra prediction math.

use fearless_simd::{Bytes as _, Simd, SimdBase, u8x16, u16x8, u16x16};

use crate::intra::{IntraDcEdge, IntraRectBlockSize};
#[cfg(target_arch = "x86_64")]
use crate::wide_kernels::{PaethFn, WideKernels};
use crate::{BitDepth, ReconError, ReconSample, Result};

pub(crate) const DIV_LUT_BITS: u8 = 7;
const DIV_LUT_PREC_BITS: u8 = 9;
#[rustfmt::skip]
const DIV_LUT: [u16; 129] = [
    512, 508, 504, 500, 496, 493, 489, 485, 482, 478, 475, 471, 468, 465, 462, 458, 455, 452, 449, 446, 443, 440, 437, 434, 431, 428, 426, 423, 420, 417, 415, 412,
    410, 407, 405, 402, 400, 397, 395, 392, 390, 388, 386, 383, 381, 379, 377, 374, 372, 370, 368, 366, 364, 362, 360, 358, 356, 354, 352, 350, 349, 347, 345, 343,
    341, 340, 338, 336, 334, 333, 331, 329, 328, 326, 324, 323, 321, 320, 318, 317, 315, 314, 312, 311, 309, 308, 306, 305, 303, 302, 301, 299, 298, 297, 295, 294,
    293, 291, 290, 289, 287, 286, 285, 284, 282, 281, 280, 279, 278, 277, 275, 274, 273, 272, 271, 270, 269, 267, 266, 265, 264, 263, 262, 261, 260, 259, 258, 257, 256,
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DcEdgeSum {
    pub(crate) sum: u32,
    pub(crate) count: u32,
}

pub(crate) fn predict_intra_dc_rect_value_from_sums<T: ReconSample>(
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    left_sum: Option<u32>,
    above_sum: Option<u32>,
) -> Result<T> {
    validate_sample_type::<T>(bit_depth)?;
    let predicted = match (left_sum, above_sum) {
        (Some(left), Some(above)) => clip1(
            approx_divide(left + above, (size.width() + size.height()) as u32)?,
            bit_depth,
        ),
        (Some(left), None) => round2_u32(left, size.log2_height()) as u16,
        (None, Some(above)) => round2_u32(above, size.log2_width()) as u16,
        (None, None) => dc_midpoint(bit_depth),
    };

    T::try_from_u16(predicted)
}

pub(crate) fn validate_sample_type<T: ReconSample>(bit_depth: BitDepth) -> Result<()> {
    if T::supports_bit_depth(bit_depth) {
        Ok(())
    } else {
        Err(ReconError::SampleTypeUnsupportedBitDepth {
            sample_type: T::TYPE_NAME,
            bit_depth,
        })
    }
}

/// Intra prediction storage that the `u16` lane kernels write to.
///
/// Every value is a `Clip1` sample of the active bit depth, and
/// [`validate_sample_type`] admits a storage type only when it holds that
/// depth, so each conversion is exact.
pub(crate) trait IntraLaneSample: ReconSample + crate::SummedSample {
    /// Converts one in-range sample.
    fn from_lane(value: u16) -> Self;

    /// Loads sixteen samples as `u16` lanes.
    fn load16<S: Simd>(simd: S, samples: &[Self; 16]) -> u16x16<S>;

    /// Stores sixteen in-range `u16` lanes.
    fn store16<S: Simd>(simd: S, values: u16x16<S>, output: &mut [Self; 16]);

    /// Stores thirty-two in-range `u16` lanes.
    fn store32<S: Simd>(simd: S, low: u16x16<S>, high: u16x16<S>, output: &mut [Self; 32]);

    /// Loads eight samples as `u16` lanes.
    fn load8<S: Simd>(simd: S, samples: &[Self; 8]) -> u16x8<S>;

    /// Stores eight in-range `u16` lanes.
    fn store8<S: Simd>(simd: S, values: u16x8<S>, output: &mut [Self; 8]);

    /// The PAETH entry of `kernels` for this sample type.
    #[cfg(target_arch = "x86_64")]
    fn wide_paeth(kernels: &WideKernels) -> PaethFn<Self>;
}

impl IntraLaneSample for u16 {
    #[inline]
    fn from_lane(value: u16) -> Self {
        value
    }

    #[inline]
    fn load16<S: Simd>(simd: S, samples: &[Self; 16]) -> u16x16<S> {
        u16x16::from_slice(simd, samples)
    }

    #[inline]
    fn store16<S: Simd>(_simd: S, values: u16x16<S>, output: &mut [Self; 16]) {
        values.store_slice(output);
    }

    #[inline]
    fn store32<S: Simd>(_simd: S, low: u16x16<S>, high: u16x16<S>, output: &mut [Self; 32]) {
        let (first, second) = output.split_at_mut(16);
        low.store_slice(first);
        high.store_slice(second);
    }

    #[inline]
    fn load8<S: Simd>(simd: S, samples: &[Self; 8]) -> u16x8<S> {
        u16x8::from_slice(simd, samples)
    }

    #[inline]
    fn store8<S: Simd>(_simd: S, values: u16x8<S>, output: &mut [Self; 8]) {
        values.store_slice(output);
    }

    #[cfg(target_arch = "x86_64")]
    #[inline]
    fn wide_paeth(kernels: &WideKernels) -> PaethFn<Self> {
        kernels.paeth_u16
    }
}

impl IntraLaneSample for u8 {
    #[inline]
    fn from_lane(value: u16) -> Self {
        value as u8
    }

    #[inline]
    fn load16<S: Simd>(simd: S, samples: &[Self; 16]) -> u16x16<S> {
        let (low, high) = simd.widen_u8x16(u8x16::from_slice(simd, samples));
        simd.combine_u16x8(low, high)
    }

    #[inline]
    fn store16<S: Simd>(simd: S, values: u16x16<S>, output: &mut [Self; 16]) {
        let (low, high): (u16x8<S>, u16x8<S>) = simd.split_u16x16(values);
        simd.relaxed_narrow_u16x8(low, high).store_slice(output);
    }

    #[inline]
    fn store32<S: Simd>(simd: S, low: u16x16<S>, high: u16x16<S>, output: &mut [Self; 32]) {
        simd.relaxed_narrow_u16x16(low, high).store_slice(output);
    }

    #[inline]
    fn load8<S: Simd>(simd: S, samples: &[Self; 8]) -> u16x8<S> {
        let bytes = fearless_simd::u64x2::splat(simd, u64::from_le_bytes(*samples));
        simd.widen_u8x16(bytes.bitcast()).0
    }

    #[inline]
    fn store8<S: Simd>(simd: S, values: u16x8<S>, output: &mut [Self; 8]) {
        let bytes: [u8; 16] = simd.relaxed_narrow_u16x8(values, values).into();
        output.copy_from_slice(&bytes[..8]); // splot-copy-ok: publish eight intra lanes
    }

    #[cfg(target_arch = "x86_64")]
    #[inline]
    fn wide_paeth(kernels: &WideKernels) -> PaethFn<Self> {
        kernels.paeth_u8
    }
}

/// Loads a run of `W` samples (4 to 64) into `C = max(1, W / 16)` lane groups.
#[inline]
pub(crate) fn load_lanes<S: Simd, P: IntraLaneSample, const W: usize, const C: usize>(
    simd: S,
    samples: &[P; W],
) -> Option<[u16x16<S>; C]> {
    if W <= 8 {
        let mut lanes = [P::from_lane(0); 8];
        *lanes.first_chunk_mut::<4>()? = *samples.first_chunk::<4>()?;
        if let (Some(lanes), Some(samples)) = (lanes.get_mut(4..W), samples.get(4..W)) {
            lanes.copy_from_slice(samples); // splot-copy-ok: widen one 8-sample run
        }
        let low = P::load8(simd, &lanes);
        return Some([simd.combine_u16x8(low, low); C]);
    }
    let mut lanes = [u16x16::splat(simd, 0); C];
    for (lanes, chunk) in lanes.iter_mut().zip(samples.as_chunks::<16>().0) {
        *lanes = P::load16(simd, chunk);
    }
    Some(lanes)
}

/// Stores the first `W` in-range lanes (4 to 64) of `C = max(1, W / 16)` lane
/// groups.
#[inline]
pub(crate) fn store_lanes<S: Simd, P: IntraLaneSample, const W: usize, const C: usize>(
    simd: S,
    lanes: [u16x16<S>; C],
    row: &mut [P; W],
) -> Option<()> {
    if W >= 32 {
        for (out, pair) in row
            .as_chunks_mut::<32>()
            .0
            .iter_mut()
            .zip(lanes.chunks_exact(2))
        {
            P::store32(simd, pair[0], pair[1], out);
        }
    } else if W == 16 {
        P::store16(simd, lanes[0], row.first_chunk_mut()?);
    } else {
        let mut samples = [P::from_lane(0); 8];
        P::store8(simd, simd.split_u16x16(lanes[0]).0, &mut samples);
        *row.first_chunk_mut::<4>()? = *samples.first_chunk::<4>()?;
        if let (Some(row), Some(samples)) = (row.get_mut(4..W), samples.get(4..W)) {
            row.copy_from_slice(samples); // splot-copy-ok: publish one 8-sample run
        }
    }
    Some(())
}

pub(crate) trait IntraEdgeError: Copy {
    fn length_mismatch(self, expected: usize, actual: usize) -> ReconError;

    fn sample_out_of_range(self, sample_index: usize, value: u16, max: u16) -> ReconError;
}

pub(crate) fn validate_intra_edge_samples<T, Edge>(
    edge: Edge,
    samples: &[T],
    expected_len: usize,
    bit_depth: BitDepth,
) -> Result<()>
where
    T: ReconSample,
    Edge: IntraEdgeError,
{
    if samples.len() != expected_len {
        return Err(edge.length_mismatch(expected_len, samples.len()));
    }

    let max = bit_depth.max_sample();
    if !crate::sample_range::samples_exceed(samples, max) {
        return Ok(());
    }
    for (sample_index, sample) in samples.iter().copied().enumerate() {
        let value = sample.to_u16();
        if value > max {
            return Err(edge.sample_out_of_range(sample_index, value, max));
        }
    }

    Ok(())
}

pub(crate) fn validate_dc_edge<T: ReconSample>(
    edge: IntraDcEdge,
    samples: Option<&[T]>,
    expected_len: usize,
    bit_depth: BitDepth,
) -> Result<Option<u32>> {
    Ok(
        validate_dc_edge_sampled_sum(edge, samples, expected_len, 1, bit_depth)?
            .map(|sampled| sampled.sum),
    )
}

pub(crate) fn validate_dc_edge_sampled_sum<T: ReconSample>(
    edge: IntraDcEdge,
    samples: Option<&[T]>,
    expected_len: usize,
    step: usize,
    bit_depth: BitDepth,
) -> Result<Option<DcEdgeSum>> {
    if step == 0 {
        return Err(ReconError::ArithmeticOverflow {
            context: "intra DC edge sampling step",
        });
    }

    let Some(samples) = samples else {
        return Ok(None);
    };

    if samples.len() != expected_len {
        return Err(ReconError::IntraPredictionEdgeLengthMismatch {
            edge,
            expected: expected_len,
            actual: samples.len(),
        });
    }

    let max = bit_depth.max_sample();
    if (step == 1 || step == 2)
        && let Some(sum) = dense_dc_edge_sum(samples, max, step == 2)
    {
        let count = if step == 1 {
            samples.len()
        } else {
            samples.len().div_ceil(2)
        } as u32;
        return Ok(Some(DcEdgeSum { sum, count }));
    }
    let mut sum = 0u32;
    let mut count = 0u32;
    for (sample_index, sample) in samples.iter().enumerate() {
        let value = sample.to_u16();
        if value > max {
            return Err(ReconError::IntraPredictionSampleOutOfRange {
                edge,
                sample_index,
                value,
                max,
            });
        }
        if sample_index % step == 0 {
            sum = sum
                .checked_add(u32::from(value))
                .ok_or(ReconError::ArithmeticOverflow {
                    context: "intra DC edge sample sum",
                })?;
            count = count.checked_add(1).ok_or(ReconError::ArithmeticOverflow {
                context: "intra DC edge sample count",
            })?;
        }
    }
    Ok(Some(DcEdgeSum { sum, count }))
}

/// The sum of every edge sample (or every even-indexed sample when
/// `every_second`) when all samples are at most `max` and the edge has at most
/// `2^16` samples, so the `u32` sum and count cannot overflow; `None` hands
/// the edge to the checked per-sample loop.
fn dense_dc_edge_sum<T: ReconSample>(samples: &[T], max: u16, every_second: bool) -> Option<u32> {
    if samples.len() > 1 << 16 {
        return None;
    }
    let backend = crate::auto_backend()?;
    if let Some(wide) = T::u16_slice(samples) {
        return (!crate::sample_range::u16_samples_exceed_with(backend, wide, max))
            .then(|| crate::sample_range::sum_samples_with(backend, wide, every_second));
    }
    T::u8_slice(samples)
        .filter(|_| max >= u16::from(u8::MAX))
        .map(|narrow| crate::sample_range::sum_samples_with(backend, narrow, every_second))
}

/// Validates intra prediction output buffer geometry, returning the required
/// buffer length. `context` labels the arithmetic-overflow error so each
/// predictor reports its own buffer-length context.
pub(crate) fn validate_output_shape(
    size: IntraRectBlockSize,
    output_len: usize,
    stride_samples: usize,
    context: &'static str,
) -> Result<usize> {
    let width = size.width();
    if stride_samples < width {
        return Err(ReconError::IntraPredictionStrideTooSmall {
            stride_samples,
            width,
        });
    }

    let required = (size.height() - 1)
        .checked_mul(stride_samples)
        .and_then(|prefix| prefix.checked_add(width))
        .ok_or(ReconError::ArithmeticOverflow { context })?;
    if output_len < required {
        return Err(ReconError::IntraPredictionOutputTooSmall {
            expected: required,
            actual: output_len,
        });
    }
    Ok(required)
}

pub(crate) fn fill_dc_rect_into<T: ReconSample>(
    size: IntraRectBlockSize,
    output: &mut [T],
    stride_samples: usize,
    compute_sample: impl FnOnce() -> Result<T>,
) -> Result<()> {
    let required = validate_output_shape(
        size,
        output.len(),
        stride_samples,
        "intra prediction output buffer length",
    )?;
    let sample = compute_sample()?;
    fill_validated_output_shape(size, output, stride_samples, required, sample);
    Ok(())
}

pub(crate) fn fill_validated_output_shape<T: ReconSample>(
    size: IntraRectBlockSize,
    output: &mut [T],
    stride_samples: usize,
    required: usize,
    sample: T,
) {
    for row_index in 0..size.height() {
        let row_start = row_index * stride_samples;
        let row_end = row_start + size.width();
        output[row_start..row_end].fill(sample);
    }
    debug_assert!(required <= output.len());
}

#[inline]
pub(crate) fn approx_divide(num: u32, den: u32) -> Result<u16> {
    if den == 0 {
        return Err(ReconError::ArithmeticOverflow {
            context: "intra DC approximate divisor",
        });
    }
    let (shift, scale) = resolve_divisor_32(den)?;
    let scaled = num
        .checked_mul(u32::from(scale))
        .ok_or(ReconError::ArithmeticOverflow {
            context: "intra DC approximate division product",
        })?;
    u16::try_from(round2_u32(scaled, shift)).map_err(|_| ReconError::ArithmeticOverflow {
        context: "intra DC approximate division result",
    })
}

pub(crate) fn resolve_division(num: i32, den: i32, shift: u8) -> i16 {
    if num == 0 || den <= 0 {
        return 0;
    }
    let sign_negative = num < 0;
    let n_abs = num.unsigned_abs();
    let d = den as u32;
    let shift_n = n_abs.ilog2() as u8;
    let shift_d = d.ilog2() as u8;
    let e_d = d - (1u32 << shift_d);
    let f_d = if shift_d > DIV_LUT_BITS {
        round2_u32(e_d, shift_d - DIV_LUT_BITS) as usize
    } else {
        (e_d << (DIV_LUT_BITS - shift_d)) as usize
    };
    let f_n = if shift_n > DIV_LUT_BITS {
        round2_u32(n_abs, shift_n - DIV_LUT_BITS)
    } else {
        n_abs << (DIV_LUT_BITS - shift_n)
    };
    let shift_add = i32::from(shift_d) - i32::from(shift_n) - i32::from(shift);
    let max = (2i32 << shift) - 1;
    let mut ret = if shift_add <= 1 {
        let shift0 = i32::from(DIV_LUT_PREC_BITS) + i32::from(DIV_LUT_BITS) + shift_add;
        if shift0 >= 0 {
            let scale = i32::from(DIV_LUT.get(f_d).copied().unwrap_or(0));
            (scale * f_n as i32) >> shift0
        } else {
            max
        }
    } else {
        0
    };
    ret = ret.min(max);
    if sign_negative {
        ret = -ret;
    }
    ret as i16
}

pub(crate) fn round2_u32(value: u32, shift: u8) -> u32 {
    let shift = u32::from(shift);
    if shift == 0 {
        value
    } else if shift < u32::BITS {
        (value >> shift) + ((value >> (shift - 1)) & 1)
    } else if shift == u32::BITS {
        value >> (u32::BITS - 1)
    } else {
        0
    }
}

macro_rules! resolve_divisor_for_width {
    ($den:ident, $one:expr, $round:path, $zero_context:literal, $lookup_context:literal) => {{
        if $den == 0 {
            return Err(ReconError::ArithmeticOverflow {
                context: $zero_context,
            });
        }

        let n = $den.ilog2() as u8;
        let e = $den - ($one << n);
        let f = if n > DIV_LUT_BITS {
            $round(e, n - DIV_LUT_BITS) as usize
        } else {
            (e << (DIV_LUT_BITS - n)) as usize
        };
        let scale = DIV_LUT
            .get(f)
            .copied()
            .ok_or(ReconError::ArithmeticOverflow {
                context: $lookup_context,
            })?;
        Ok((n + DIV_LUT_PREC_BITS, scale))
    }};
}

/// AV2 §7.13.2.9 / §7.13.2.12 `resolve_divisor(D)`: decomposes `D` so that
/// `1/D ≈ scale / 2^shift`, returning `(shift, scale)` with `scale` at
/// `DIV_LUT_PREC_BITS` precision. Matches AVM `resolve_divisor_32`
/// (`warped_motion.h`): `shift = get_msb(D)`, the lookup index `f` is the top
/// `DIV_LUT_BITS` bits of `D` after resetting its MSB, and the returned shift is
/// `get_msb(D) + DIV_LUT_PREC_BITS`. Shared by the IBP DC modifier, the
/// §7.13.2.9 IBP angular weights process, and the §7.13.3.22 warp division.
///
/// # Errors
/// Returns [`ReconError::ArithmeticOverflow`] for a zero divisor or an
/// out-of-table lookup index.
pub fn resolve_divisor(den: u64) -> Result<(u8, u16)> {
    resolve_divisor_for_width!(
        den,
        1u64,
        round2_u64,
        "intra DC divisor resolution",
        "intra DC divisor lookup"
    )
}

#[inline]
pub(crate) fn resolve_divisor_32(den: u32) -> Result<(u8, u16)> {
    resolve_divisor_for_width!(
        den,
        1u32,
        round2_u32,
        "32-bit divisor resolution",
        "32-bit divisor lookup"
    )
}

fn round2_u64(value: u64, shift: u8) -> u64 {
    if shift == 0 {
        return value;
    }
    let rounding = 1u64 << (shift - 1);
    (value + rounding) >> shift
}

pub(crate) fn clip1(value: u16, bit_depth: BitDepth) -> u16 {
    value.min(bit_depth.max_sample())
}

pub(crate) fn dc_midpoint(bit_depth: BitDepth) -> u16 {
    1u16 << (bit_depth.bits() - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The dense step-1 sum must equal the sampled sum, leave an out-of-range
    /// sample to the per-sample error with its index, and leave a sum that
    /// overflows `u32` to the checked overflow error.
    #[test]
    fn dense_dc_edge_sum_matches_the_checked_loop() {
        let edge = IntraDcEdge::Left;
        for len in [1usize, 4, 15, 16, 17, 64] {
            let wide: Vec<u16> = (0..len).map(|i| (i * 131 % 1024) as u16).collect();
            let sum = wide.iter().map(|&v| u32::from(v)).sum::<u32>();
            let expected = Some(DcEdgeSum {
                sum,
                count: len as u32,
            });
            let got = validate_dc_edge_sampled_sum(edge, Some(&wide), len, 1, BitDepth::Ten);
            assert_eq!(got.unwrap(), expected);
            let narrow: Vec<u8> = wide.iter().map(|&v| (v >> 2) as u8).collect();
            let sum = narrow.iter().map(|&v| u32::from(v)).sum::<u32>();
            let got = validate_dc_edge_sampled_sum(edge, Some(&narrow), len, 1, BitDepth::Eight);
            assert_eq!(got.unwrap().map(|s| s.sum), Some(sum));
        }
        let mut wide = vec![7u16; 20];
        wide[17] = 1024;
        assert!(matches!(
            validate_dc_edge_sampled_sum(edge, Some(&wide), 20, 1, BitDepth::Ten),
            Err(ReconError::IntraPredictionSampleOutOfRange {
                sample_index: 17,
                value: 1024,
                ..
            })
        ));
        let len = (u32::MAX / 1023) as usize + 1;
        let wide = vec![1023u16; len];
        assert!(matches!(
            validate_dc_edge_sampled_sum(edge, Some(&wide), len, 1, BitDepth::Ten),
            Err(ReconError::ArithmeticOverflow { .. })
        ));
    }

    #[test]
    fn step_two_dc_edge_sum_matches_scalar_oracle_and_checks_all_samples() {
        let edge = IntraDcEdge::Left;
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = |bound: u64| {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            (state.wrapping_mul(0x2545_f491_4f6c_dd1d) % bound) as u16
        };
        for len in [1usize, 2, 7, 8, 9, 15, 16, 17, 31, 32, 33, 64, 67] {
            for pattern in 0..4u8 {
                let wide: Vec<u16> = (0..len)
                    .map(|i| match pattern {
                        0 => 0,
                        1 => 1023,
                        2 => {
                            if i % 2 == 0 {
                                0
                            } else {
                                1023
                            }
                        }
                        _ => next(1024),
                    })
                    .collect();
                let expected = Some(DcEdgeSum {
                    sum: wide.iter().step_by(2).map(|&v| u32::from(v)).sum(),
                    count: len.div_ceil(2) as u32,
                });
                let got =
                    validate_dc_edge_sampled_sum(edge, Some(&wide), len, 2, BitDepth::Ten).unwrap();
                assert_eq!(got, expected, "u16 len={len} pattern={pattern}");

                let narrow: Vec<u8> = wide.iter().map(|&v| (v >> 2) as u8).collect();
                let expected_u8 = Some(DcEdgeSum {
                    sum: narrow.iter().step_by(2).map(|&v| u32::from(v)).sum(),
                    count: len.div_ceil(2) as u32,
                });
                let got_u8 =
                    validate_dc_edge_sampled_sum(edge, Some(&narrow), len, 2, BitDepth::Eight)
                        .unwrap();
                assert_eq!(got_u8, expected_u8, "u8 len={len} pattern={pattern}");
            }
        }
        for bad_idx in [0usize, 1, 16, 17, 19] {
            let mut wide = vec![7u16; 20];
            wide[bad_idx] = 1024;
            assert!(matches!(
                validate_dc_edge_sampled_sum(edge, Some(&wide), 20, 2, BitDepth::Ten),
                Err(ReconError::IntraPredictionSampleOutOfRange {
                    sample_index,
                    value: 1024,
                    ..
                }) if sample_index == bad_idx
            ));
        }
    }
}
