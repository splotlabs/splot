// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Shared DC intra prediction math.

use fearless_simd::{Bytes as _, Simd, SimdBase, u8x16, u16x8, u16x16};

use crate::intra::IntraRectBlockSize;
#[cfg(target_arch = "x86_64")]
use crate::wide_kernels::{PaethFn, WideKernels};
use crate::{BitDepth, PlaneId, ReconError, ReconSample, Result};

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

pub(crate) trait IntraLaneSample: ReconSample + crate::SummedSample {
    fn from_lane(value: u16) -> Self;

    fn load16<S: Simd>(simd: S, samples: &[Self; 16]) -> u16x16<S>;

    fn store16<S: Simd>(simd: S, values: u16x16<S>, output: &mut [Self; 16]);

    fn store32<S: Simd>(simd: S, low: u16x16<S>, high: u16x16<S>, output: &mut [Self; 32]);

    fn load8<S: Simd>(simd: S, samples: &[Self; 8]) -> u16x8<S>;

    fn store8<S: Simd>(simd: S, values: u16x8<S>, output: &mut [Self; 8]);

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

#[inline]
pub(crate) fn validate_intra_edge_samples<T: ReconSample>(
    samples: &[T],
    expected_len: usize,
    bit_depth: BitDepth,
) -> Result<()> {
    if samples.len() != expected_len {
        return Err(ReconError::BufferLengthMismatch {
            expected: expected_len,
            actual: samples.len(),
        });
    }
    let max = bit_depth.max_sample();
    if samples.len() == 1 {
        return if samples[0].to_u16() > max {
            find_exceeded_sample(samples, max)
        } else {
            Ok(())
        };
    }
    if !crate::sample_range::samples_exceed(samples, max) {
        return Ok(());
    }
    find_exceeded_sample(samples, max)
}

#[cold]
fn find_exceeded_sample<T: ReconSample>(samples: &[T], max: u16) -> Result<()> {
    for (sample_index, sample) in samples.iter().copied().enumerate() {
        let value = sample.to_u16();
        if value > max {
            return Err(ReconError::SampleOutOfRange {
                plane: PlaneId::Y,
                sample_index,
                value,
                max,
            });
        }
    }
    Ok(())
}

pub(crate) fn validate_dc_edge<T: ReconSample>(
    samples: Option<&[T]>,
    expected_len: usize,
    bit_depth: BitDepth,
) -> Result<Option<u32>> {
    Ok(
        validate_dc_edge_sampled_sum(samples, expected_len, 1, bit_depth)?
            .map(|sampled| sampled.sum),
    )
}

pub(crate) fn validate_dc_edge_sampled_sum<T: ReconSample>(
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
        return Err(ReconError::BufferLengthMismatch {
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
    validate_intra_edge_samples(samples, expected_len, bit_depth)?;
    for sample in samples.iter().step_by(step) {
        sum =
            sum.checked_add(u32::from(sample.to_u16()))
                .ok_or(ReconError::ArithmeticOverflow {
                    context: "intra DC edge sample sum",
                })?;
        count = count.checked_add(1).ok_or(ReconError::ArithmeticOverflow {
            context: "intra DC edge sample count",
        })?;
    }
    Ok(Some(DcEdgeSum { sum, count }))
}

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

pub(crate) fn validate_output_shape(
    size: IntraRectBlockSize,
    output_len: usize,
    stride_samples: usize,
    context: &'static str,
) -> Result<usize> {
    let width = size.width();
    if stride_samples < width {
        return Err(ReconError::StrideTooSmall {
            stride_samples,
            storage_width: width,
        });
    }

    let required = (size.height() - 1)
        .checked_mul(stride_samples)
        .and_then(|prefix| prefix.checked_add(width))
        .ok_or(ReconError::ArithmeticOverflow { context })?;
    if output_len < required {
        return Err(ReconError::BufferLengthMismatch {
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
    let scale_lut = |val: u32, s: u8| {
        if s > DIV_LUT_BITS {
            round2_u32(val, s - DIV_LUT_BITS)
        } else {
            val << (DIV_LUT_BITS - s)
        }
    };
    let (n_abs, d) = (num.unsigned_abs(), den as u32);
    let (shift_n, shift_d) = (n_abs.ilog2() as u8, d.ilog2() as u8);
    let f_d = scale_lut(d - (1u32 << shift_d), shift_d) as usize;
    let f_n = scale_lut(n_abs, shift_n);
    let shift_add = i32::from(shift_d) - i32::from(shift_n) - i32::from(shift);
    let max = (2i32 << shift) - 1;
    let mut ret = if shift_add <= 1 {
        let shift0 = i32::from(DIV_LUT_PREC_BITS) + i32::from(DIV_LUT_BITS) + shift_add;
        if shift0 >= 0 {
            (i32::from(DIV_LUT.get(f_d).copied().unwrap_or(0)) * f_n as i32) >> shift0
        } else {
            max
        }
    } else {
        0
    }
    .min(max);
    if num < 0 {
        ret = -ret;
    }
    ret as i16
}

pub(crate) fn round2_u32(value: u32, shift: u8) -> u32 {
    splot_core::math::round2_unsigned(u64::from(value), u32::from(shift)) as u32
}

/// AV2 §7.13.2.9 / §7.13.2.12 `resolve_divisor(D)`: decomposes `D` so that `1/D ≈ scale / 2^shift`, returning `(shift, scale)` with `scale` at `DIV_LUT_PREC_BITS` precision.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn resolve_divisor(den: u64) -> Result<(u8, u16)> {
    if den == 0 {
        return Err(ReconError::ArithmeticOverflow {
            context: "intra DC divisor resolution",
        });
    }
    let n = den.ilog2() as u8;
    let e = den - (1u64 << n);
    let f = if n > DIV_LUT_BITS {
        let s = n - DIV_LUT_BITS;
        ((e + (1u64 << (s - 1))) >> s) as usize
    } else {
        (e << (DIV_LUT_BITS - n)) as usize
    };
    let scale = DIV_LUT
        .get(f)
        .copied()
        .ok_or(ReconError::ArithmeticOverflow {
            context: "intra DC divisor lookup",
        })?;
    Ok((n + DIV_LUT_PREC_BITS, scale))
}

#[inline]
pub(crate) fn resolve_divisor_32(den: u32) -> Result<(u8, u16)> {
    resolve_divisor(u64::from(den))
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

    #[test]
    fn dc_edge_sums_match_scalar_oracle_and_reject_errors() {
        let mut st = 0x2545_f491_4f6c_dd1du64;
        for step in [1usize, 2] {
            for len in [1usize, 4, 8, 15, 16, 17, 32, 64, 67] {
                for pat in 0..4u8 {
                    let wide: Vec<u16> = (0..len)
                        .map(|i| match pat {
                            0 => 0,
                            1 => 1023,
                            2 => {
                                if i % 2 == 0 {
                                    0
                                } else {
                                    1023
                                }
                            }
                            _ => {
                                st ^= st >> 12;
                                st ^= st << 25;
                                st ^= st >> 27;
                                (st.wrapping_mul(0x2545_f491_4f6c_dd1d) % 1024) as u16
                            }
                        })
                        .collect();
                    let exp = Some(DcEdgeSum {
                        sum: wide.iter().step_by(step).map(|&v| u32::from(v)).sum(),
                        count: len.div_ceil(step) as u32,
                    });
                    assert_eq!(
                        validate_dc_edge_sampled_sum(Some(&wide), len, step, BitDepth::Ten)
                            .unwrap(),
                        exp
                    );
                    let narrow: Vec<u8> = wide.iter().map(|&v| (v >> 2) as u8).collect();
                    let exp8 = Some(DcEdgeSum {
                        sum: narrow.iter().step_by(step).map(|&v| u32::from(v)).sum(),
                        count: len.div_ceil(step) as u32,
                    });
                    assert_eq!(
                        validate_dc_edge_sampled_sum(Some(&narrow), len, step, BitDepth::Eight)
                            .unwrap(),
                        exp8
                    );
                }
            }
            let mut bad = vec![7u16; 20];
            bad[17] = 1024;
            assert!(matches!(
                validate_dc_edge_sampled_sum(Some(&bad), 20, step, BitDepth::Ten),
                Err(ReconError::SampleOutOfRange { .. })
            ));
        }
        let len = (u32::MAX / 1023) as usize + 1;
        assert!(matches!(
            validate_dc_edge_sampled_sum(Some(&vec![1023u16; len]), len, 1, BitDepth::Ten),
            Err(ReconError::ArithmeticOverflow { .. })
        ));
    }
}
