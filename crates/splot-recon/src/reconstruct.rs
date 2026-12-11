// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.14.3 reconstruct residual-addition step.

use fearless_simd::{
    Bytes as _, Simd, SimdBase as _, SimdInt as _, SimdNarrow as _, SimdWiden as _, i16x16, i32x4,
    i32x8, u8x16, u16x8, u16x16, u32x4, u32x8, u64x2,
};

#[cfg(target_arch = "x86_64")]
use core::arch::x86_64::{
    __m128i, __m256i, _mm_adds_epi16, _mm_cvtepu8_epi16, _mm_min_epu8, _mm_packs_epi32,
    _mm_packus_epi16, _mm256_adds_epi16, _mm256_castsi256_si128, _mm256_cvtepu8_epi16,
    _mm256_extracti128_si256, _mm256_packs_epi32, _mm256_packus_epi16, _mm256_permute4x64_epi64,
};
#[cfg(target_arch = "x86_64")]
use fearless_simd::{Avx2, SimdInto as _};
use splot_core::simd::SimdBackend;

use crate::intra_dc_math::validate_sample_type;
use crate::{BitDepth, ReconError, ReconSample, Result};

#[cfg(test)]
pub(crate) fn reconstruct_add_residual<T: ReconSample>(
    prediction: &[T],
    residual: &[i32],
    bit_depth: BitDepth,
    out: &mut [T],
) -> Result<()> {
    reconstruct_add_residual_with(crate::test_backend(), prediction, residual, bit_depth, out)
}

/// Applies the AV2 § 7.14.3 residual-addition step to a block of predicted samples using `backend`, writing `out`.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn reconstruct_add_residual_with<T: ReconSample>(
    backend: SimdBackend,
    prediction: &[T],
    residual: &[i32],
    bit_depth: BitDepth,
    out: &mut [T],
) -> Result<()> {
    validate_sample_type::<T>(bit_depth)?;
    if prediction.len() != residual.len() || out.len() != prediction.len() {
        let actual = if residual.len() != prediction.len() {
            residual.len()
        } else {
            out.len()
        };
        return Err(ReconError::BufferLengthMismatch {
            expected: prediction.len(),
            actual,
        });
    }
    let max_sample = bit_depth.max_sample();
    validate_prediction_range(backend, prediction, max_sample)?;
    add_residual_slice(
        backend,
        Some(prediction),
        residual,
        i32::from(max_sample),
        out,
    );
    Ok(())
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn add_block_residual_into_rows_with<T: ReconSample>(
    backend: SimdBackend,
    prediction: &[T],
    residual: &[i32],
    bit_depth: BitDepth,
    out: &mut [T],
    out_stride: usize,
    width: usize,
    height: usize,
) -> Result<()> {
    let max_sample = validate_add_block_residual::<T>(
        prediction.len(),
        residual.len(),
        bit_depth,
        out.len(),
        out_stride,
        width,
        height,
    )?;
    validate_prediction_range(backend, prediction, max_sample)?;
    let max = i32::from(max_sample);
    if let (Some(prediction), Some(out)) = (T::u16_slice(prediction), T::u16_slice_mut(out)) {
        splot_core::with_simd!(backend, simd => {
            for row in 0..height {
                let source = row * width;
                let target = row * out_stride;
                add_residual_u16_lanes(
                    simd,
                    Some(&prediction[source..source + width]),
                    &residual[source..source + width],
                    max,
                    &mut out[target..target + width],
                );
            }
        });
    } else if let (Some(prediction), Some(out)) = (T::u8_slice(prediction), T::u8_slice_mut(out)) {
        #[cfg(target_arch = "x86_64")]
        let avx2 = backend.avx2_token();
        splot_core::with_simd!(backend, simd => {
            for row in 0..height {
                let source = row * width;
                let target = row * out_stride;
                add_residual_u8_lanes(
                    simd,
                    #[cfg(target_arch = "x86_64")]
                    avx2,
                    Some(&prediction[source..source + width]),
                    &residual[source..source + width],
                    max,
                    &mut out[target..target + width],
                );
            }
        });
    }
    Ok(())
}

fn validate_add_block_residual<T: ReconSample>(
    prediction_len: usize,
    residual_len: usize,
    bit_depth: BitDepth,
    out_len: usize,
    out_stride: usize,
    width: usize,
    height: usize,
) -> Result<u16> {
    validate_sample_type::<T>(bit_depth)?;
    if width == 0 || height == 0 {
        return Err(ReconError::ZeroDimension {
            field: "residual destination rectangle",
        });
    }
    debug_assert!(out_stride >= width);
    let samples = width
        .checked_mul(height)
        .ok_or(ReconError::ArithmeticOverflow {
            context: "residual destination sample count",
        })?;
    if prediction_len != samples || residual_len != samples {
        let actual = if prediction_len != samples {
            prediction_len
        } else {
            residual_len
        };
        return Err(ReconError::BufferLengthMismatch {
            expected: samples,
            actual,
        });
    }
    let span = (height - 1)
        .checked_mul(out_stride)
        .and_then(|offset| offset.checked_add(width))
        .ok_or(ReconError::ArithmeticOverflow {
            context: "residual destination row span",
        })?;
    if out_len < span {
        return Err(ReconError::BufferLengthMismatch {
            expected: span,
            actual: out_len,
        });
    }
    Ok(bit_depth.max_sample())
}

#[cold]
fn find_out_of_range_prediction<T: ReconSample>(prediction: &[T], max_sample: u16) -> Result<()> {
    for &pred in prediction {
        let value = pred.to_u16();
        if value > max_sample {
            return Err(ReconError::SampleValueUnsupportedStorage {
                sample_type: "prediction",
                value,
                max: max_sample,
            });
        }
    }
    Ok(())
}

fn validate_prediction_range<T: ReconSample>(
    backend: SimdBackend,
    prediction: &[T],
    max_sample: u16,
) -> Result<()> {
    if !crate::sample_range::samples_exceed_with(backend, prediction, max_sample) {
        return Ok(());
    }
    find_out_of_range_prediction(prediction, max_sample)
}

#[inline]
fn add_residual_slice<T: ReconSample>(
    backend: SimdBackend,
    prediction: Option<&[T]>,
    residual: &[i32],
    max: i32,
    out: &mut [T],
) {
    if let Some(out) = T::u16_slice_mut(out) {
        let pred = prediction.and_then(T::u16_slice);
        let len = out
            .len()
            .min(residual.len())
            .min(pred.map_or(usize::MAX, <[u16]>::len));
        splot_core::with_simd!(backend, simd => {
            add_residual_u16_lanes(simd, pred.map(|p| &p[..len]), &residual[..len], max, &mut out[..len]);
        });
    } else if let Some(out) = T::u8_slice_mut(out) {
        let pred = prediction.and_then(T::u8_slice);
        splot_core::with_simd!(backend, simd => {
            add_residual_u8_lanes(
                simd,
                #[cfg(target_arch = "x86_64")]
                backend.avx2_token(),
                pred,
                residual,
                max,
                out,
            );
        });
    }
}

#[cfg(test)]
pub(crate) fn add_residual_in_place_with<T: ReconSample>(
    backend: SimdBackend,
    samples: &mut [T],
    residual: &[i32],
    max: i32,
) {
    add_residual_slice(backend, None, residual, max, samples);
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn add_residual_rows_in_place_with<T: ReconSample>(
    backend: SimdBackend,
    samples: &mut [T],
    base: usize,
    stride: usize,
    width: usize,
    height: usize,
    residual: &[i32],
    source_stride: usize,
    width_shift: usize,
    height_shift: usize,
    max: i32,
) {
    macro_rules! run_rows {
        ($simd:expr, $samples:expr, $add_row:expr) => {{
            let width = width.min(source_stride << width_shift);
            let mut duplicated = [0i32; 64];
            if width_shift == 0 {
                for row in 0..height {
                    let src = &residual[(row >> height_shift) * source_stride..][..width];
                    let target_start = base + row * stride;
                    $add_row(src, &mut $samples[target_start..target_start + width]);
                }
            } else {
                let mut row = 0;
                while row < height {
                    let src_row = row >> height_shift;
                    let src = &residual[src_row * source_stride..][..source_stride];
                    crate::inverse_transform_2d_outer::duplicate_columns_lanes(
                        $simd,
                        src,
                        &mut duplicated,
                    );
                    let target_start = base + row * stride;
                    $add_row(
                        &duplicated[..width],
                        &mut $samples[target_start..target_start + width],
                    );
                    if height_shift != 0 && row + 1 < height {
                        let next_start = base + (row + 1) * stride;
                        $add_row(
                            &duplicated[..width],
                            &mut $samples[next_start..next_start + width],
                        );
                        row += 2;
                    } else {
                        row += 1;
                    }
                }
            }
        }};
    }
    if let Some(samples) = T::u16_slice_mut(samples) {
        splot_core::with_simd!(backend, simd => {
            run_rows!(simd, samples, |src: &[i32], dst: &mut [u16]| {
                add_residual_u16_lanes(simd, None, src, max, dst);
            });
        });
    } else if let Some(samples) = T::u8_slice_mut(samples) {
        #[cfg(target_arch = "x86_64")]
        let avx2 = backend.avx2_token();
        splot_core::with_simd!(backend, simd => {
            run_rows!(simd, samples, |src: &[i32], dst: &mut [u8]| {
                add_residual_u8_lanes(
                    simd,
                    #[cfg(target_arch = "x86_64")]
                    avx2,
                    None,
                    src,
                    max,
                    dst,
                );
            });
        });
    }
}

#[inline]
fn add_residual_u16_lanes<S: Simd>(
    simd: S,
    prediction: Option<&[u16]>,
    residual: &[i32],
    max: i32,
    out: &mut [u16],
) {
    let (out_groups, out) = out.as_chunks_mut::<8>();
    let (residual_groups, residual) = residual.as_chunks::<8>();
    let pred_tail = if let Some(prediction) = prediction {
        let (pred_groups, tail) = prediction.as_chunks::<8>();
        for ((slot, &pred), res) in out_groups.iter_mut().zip(pred_groups).zip(residual_groups) {
            *slot = add_residual_lanes(simd, pred, res, max);
        }
        Some(tail)
    } else {
        for (slot, res) in out_groups.iter_mut().zip(residual_groups) {
            *slot = add_residual_lanes(simd, *slot, res, max);
        }
        None
    };
    add_residual_u16_tail(simd, pred_tail, residual, max, out);
}

#[inline]
fn add_residual_u16_tail<S: Simd>(
    simd: S,
    prediction: Option<&[u16]>,
    residual: &[i32],
    max: i32,
    out: &mut [u16],
) {
    splot_core::in_scope!(simd, {
        let len = out.len().min(residual.len());
        let mut start = 0;
        if let (Some(slot), Some(res)) = (out.first_chunk::<4>(), residual.first_chunk::<4>()) {
            let pred = prediction
                .and_then(<[u16]>::first_chunk::<4>)
                .unwrap_or(slot);
            let sum = add_residual_lanes(simd, *pred, res, max);
            if let Some(slot) = out.first_chunk_mut::<4>() {
                *slot = sum;
            }
            start = 4;
        }
        if start >= len {
            return;
        }
        let n = len - start;
        let (mut pred, mut res) = ([0u16; 4], [0i32; 4]);
        pred[..n].copy_from_slice(&prediction.unwrap_or(&*out)[start..len]); // splot-copy-ok: zero-padded lane group
        res[..n].copy_from_slice(&residual[start..len]); // splot-copy-ok: zero-padded lane group
        let sum = add_residual_lanes(simd, pred, &res, max);
        out[start..len].copy_from_slice(&sum[..n]); // splot-copy-ok: the group's own lanes
    });
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn add_residual_u8_lanes<S: Simd>(
    simd: S,
    #[cfg(target_arch = "x86_64")] avx2: Option<Avx2>,
    prediction: Option<&[u8]>,
    residual: &[i32],
    max: i32,
    out: &mut [u8],
) {
    let mut done = 0;
    macro_rules! lanes {
        ($lanes:literal) => {
            while let (Some(slot), Some(res)) = (
                out.get_mut(done..done + $lanes),
                residual.get(done..done + $lanes),
            ) {
                let pred = match prediction {
                    Some(prediction) => prediction.get(done..done + $lanes),
                    None => Some(&*slot),
                };
                let (Some(pred), Ok(res)) = (
                    pred.and_then(|p| p.first_chunk::<$lanes>()),
                    <&[i32; $lanes]>::try_from(res),
                ) else {
                    break;
                };
                let value = clip_add_u8(
                    simd,
                    #[cfg(target_arch = "x86_64")]
                    avx2,
                    pred,
                    res,
                    max,
                );
                slot.copy_from_slice(&value); // splot-copy-ok: one residual lane group
                done += $lanes;
            }
        };
    }
    lanes!(16);
    lanes!(8);
    lanes!(4);
    let len = out.len().min(residual.len());
    if let Some(source) = prediction.unwrap_or(&*out).get(done..len)
        && !source.is_empty()
    {
        let n = len - done;
        let (mut pred, mut res) = ([0u8; 4], [0i32; 4]);
        pred[..n].copy_from_slice(source); // splot-copy-ok: zero-padded lane group
        res[..n].copy_from_slice(&residual[done..len]); // splot-copy-ok: zero-padded lane group
        let sum = clip_add_u8(
            simd,
            #[cfg(target_arch = "x86_64")]
            avx2,
            &pred,
            &res,
            max,
        );
        out[done..len].copy_from_slice(&sum[..n]); // splot-copy-ok: the group's own lanes
    }
}

#[inline]
pub(crate) fn add_constant_u8_rows_with(
    backend: SimdBackend,
    samples: &mut [u8],
    geometry: (usize, usize, usize, usize),
    residual: i32,
) {
    let mag = residual.unsigned_abs().min(255) as u8;
    let (plus, minus) = if residual < 0 { (0, mag) } else { (mag, 0) };
    splot_core::with_simd!(backend, simd => {
        let (plus, minus) = (u8x16::splat(simd, plus), u8x16::splat(simd, minus));
        add_constant_rows::<u8, 16>(samples, geometry, |v| {
            let v = simd.saturating_add_u8x16(u8x16::load_array(simd, v), plus);
            simd.saturating_sub_u8x16(v, minus).into()
        });
    });
}

#[inline]
pub(crate) fn add_constant_u16_rows_with(
    backend: SimdBackend,
    samples: &mut [u16],
    geometry: (usize, usize, usize, usize),
    residual: i32,
    max_sample: u16,
) {
    let plus = residual.clamp(0, i32::from(max_sample)) as u16;
    let minus = if residual < 0 {
        residual.unsigned_abs().min(u32::from(u16::MAX)) as u16
    } else {
        0
    };
    splot_core::with_simd!(backend, simd => {
        let (plus, minus, max) = (
            u16x8::splat(simd, plus),
            u16x8::splat(simd, minus),
            u16x8::splat(simd, max_sample),
        );
        add_constant_rows::<u16, 8>(samples, geometry, |v| {
            let v = simd.saturating_add_u16x8(u16x8::load_array(simd, v), plus);
            simd.min_u16x8(simd.saturating_sub_u16x8(v, minus), max).into()
        });
    });
}

#[inline]
fn add_constant_rows<T: Copy + Default, const LANES: usize>(
    samples: &mut [T],
    (base, stride, width, height): (usize, usize, usize, usize),
    add: impl Fn([T; LANES]) -> [T; LANES],
) {
    macro_rules! rows {
        ($width:expr) => {
            for row in 0..height {
                let Some(row) = samples
                    .get_mut(base + row * stride..)
                    .and_then(|r| r.get_mut(..$width))
                else {
                    break;
                };
                let (groups, tail) = row.as_chunks_mut::<LANES>();
                for group in groups {
                    *group = add(*group);
                }
                if !tail.is_empty() {
                    let mut lanes = [T::default(); LANES];
                    let len = tail.len();
                    lanes[..len].copy_from_slice(tail); // splot-copy-ok: zero-padded lane group
                    tail.copy_from_slice(&add(lanes)[..len]); // splot-copy-ok: the group's own lanes
                }
            }
        };
    }
    match width {
        4 => rows!(4),
        8 => rows!(8),
        16 => rows!(16),
        32 => rows!(32),
        _ => rows!(width),
    }
}

#[inline]
fn clip_add_u8<S: Simd, const LANES: usize>(
    simd: S,
    #[cfg(target_arch = "x86_64")] avx2: Option<Avx2>,
    prediction: &[u8; LANES],
    residual: &[i32; LANES],
    max: i32,
) -> [u8; LANES] {
    let (pred, res) = (&prediction[..], &residual[..]);
    #[cfg(target_arch = "x86_64")]
    if let (Some(token), Ok(pred), Some((lo, hi))) =
        (avx2, <&[u8; 16]>::try_from(pred), res.split_at_checked(8))
    {
        let sum = clip_add_u8x16_avx2(
            token,
            u8x16::from_slice(token, pred).into(),
            i32x8::from_slice(token, lo).into(),
            i32x8::from_slice(token, hi).into(),
            u8x16::splat(token, max as u8).into(),
        );
        let sum: u8x16<Avx2> = sum.simd_into(token);
        let mut out = [0u8; LANES];
        out.copy_from_slice(&sum.as_slice()[..LANES]); // splot-copy-ok: one residual lane group
        return out;
    }
    #[cfg(target_arch = "x86_64")]
    if let (Some(token), Ok(pred), Ok(res)) =
        (avx2, <[u8; 8]>::try_from(pred), <&[i32; 8]>::try_from(res))
    {
        let sum = clip_add_u8x8_avx2(
            token,
            u64x2::from_slice(token, &[u64::from_le_bytes(pred), 0]).into(),
            i32x8::from_slice(token, res).into(),
            u8x16::splat(token, max as u8).into(),
        );
        let sum: u8x16<Avx2> = sum.simd_into(token);
        let mut out = [0u8; LANES];
        out.copy_from_slice(&sum.as_slice()[..LANES]); // splot-copy-ok: one residual lane group
        return out;
    }
    let (pred, res) = if let (Ok(pred), Some((lo, hi))) =
        (<&[u8; 16]>::try_from(pred), res.split_at_checked(8))
    {
        (
            u8x16::from_slice(simd, pred),
            i32x8::from_slice(simd, lo).saturating_narrow(i32x8::from_slice(simd, hi)),
        )
    } else if let (Ok(pred), Ok(res)) = (<[u8; 8]>::try_from(pred), <&[i32; 8]>::try_from(res)) {
        (
            u64x2::from_slice(simd, &[u64::from_le_bytes(pred), 0]).bitcast(),
            i32x8::from_slice(simd, res).saturating_narrow(i32x8::splat(simd, 0)),
        )
    } else if let (Ok(pred), Ok(res)) = (<[u8; 4]>::try_from(pred), <&[i32; 4]>::try_from(res)) {
        let res = i32x4::from_slice(simd, res);
        (
            u32x4::from_slice(simd, &[u32::from_le_bytes(pred), 0, 0, 0]).bitcast(),
            simd.combine_i32x4(res, res)
                .saturating_narrow(i32x8::splat(simd, 0)),
        )
    } else {
        return [0; LANES];
    };
    let (lo, hi) = pred.widen();
    let pred: i16x16<S> = simd.combine_u16x8(lo, hi).bitcast();
    let sum = pred
        .saturating_add(res)
        .max(i16x16::splat(simd, 0))
        .min(i16x16::splat(simd, max as i16))
        .bitcast::<u16x16<S>>();
    let sum: [u8; 32] = sum.narrow(sum).into();
    let mut out = [0u8; LANES];
    out.copy_from_slice(&sum[..LANES]); // splot-copy-ok: one residual lane group
    out
}

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    #[inline]
    fn clip_add_u8x16_avx2(
        token: Avx2,
        prediction: __m128i,
        lo: __m256i,
        hi: __m256i,
        max: __m128i,
    ) -> __m128i {
        let residual = _mm256_permute4x64_epi64::<0xd8>(_mm256_packs_epi32(lo, hi));
        let sum = _mm256_adds_epi16(_mm256_cvtepu8_epi16(prediction), residual);
        let packed = _mm256_packus_epi16(sum, sum);
        let packed = _mm256_castsi256_si128(_mm256_permute4x64_epi64::<0x08>(packed));
        _mm_min_epu8(packed, max)
    }
);

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    #[inline]
    fn clip_add_u8x8_avx2(
        token: Avx2,
        prediction: __m128i,
        residual: __m256i,
        max: __m128i,
    ) -> __m128i {
        let residual = _mm_packs_epi32(
            _mm256_castsi256_si128(residual),
            _mm256_extracti128_si256::<1>(residual),
        );
        let sum = _mm_adds_epi16(_mm_cvtepu8_epi16(prediction), residual);
        _mm_min_epu8(_mm_packus_epi16(sum, sum), max)
    }
);

#[inline]
fn add_residual_lanes<S: Simd, const LANES: usize>(
    simd: S,
    prediction: [u16; LANES],
    residual: &[i32; LANES],
    max: i32,
) -> [u16; LANES] {
    let (pred, res) = (&prediction[..], &residual[..]);
    let (pred, res) =
        if let (Ok(pred), Ok(res)) = (<&[u16; 8]>::try_from(pred), <&[i32; 8]>::try_from(res)) {
            (u16x8::from_slice(simd, pred), i32x8::from_slice(simd, res))
        } else if let (Ok(&[p0, p1, p2, p3]), Ok(res)) =
            (<&[u16; 4]>::try_from(pred), <&[i32; 4]>::try_from(res))
        {
            let res = i32x4::from_slice(simd, res);
            (
                u16x8::from_slice(simd, &[p0, p1, p2, p3, 0, 0, 0, 0]),
                simd.combine_i32x4(res, res),
            )
        } else {
            return [0; LANES];
        };
    let (lo, hi) = pred.widen();
    let pred: i32x8<S> = simd.combine_u32x4(lo, hi).bitcast();
    let sum = pred
        .saturating_add(res)
        .max(i32x8::splat(simd, 0))
        .min(i32x8::splat(simd, max))
        .bitcast::<u32x8<S>>();
    let sum: [u16; 16] = sum.narrow(sum).into();
    let mut out = [0u16; LANES];
    out.copy_from_slice(&sum[..LANES]); // splot-copy-ok: one residual lane group
    out
}

#[cfg(test)]
mod tests {

    #[test]
    #[ignore = "isolated kernel timing"]
    fn kernel_timing_strided_residual() {
        use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
        use splot_core::simd::{ResolvedBackend, SimdPolicy};
        use std::hint::black_box;

        fn case<T: ReconSample>(
            depth: BitDepth,
            (policy, resolved): (SimdPolicy, ResolvedBackend),
        ) {
            const SIDE: usize = 64;
            const STRIDE: usize = 73;
            const OFFSET: usize = STRIDE + 3;
            let max = depth.max_sample();
            let samples = SIDE * SIDE;
            let prediction: Vec<T> = (0..samples)
                .map(|i| T::try_from_u16((i as u16 * 13 + 19) & max).unwrap())
                .collect();
            let residual: Vec<_> = (0..samples)
                .map(|i| [i32::MIN, -257, -11, 0, 29, 255, 701, i32::MAX][i % 8])
                .collect();
            let mut expected = vec![max; STRIDE * (SIDE + 2)];
            let mut out = vec![T::try_from_u16(max).unwrap(); expected.len()];
            for (i, (&prediction, &delta)) in prediction.iter().zip(&residual).enumerate() {
                let at = OFFSET + (i / SIDE) * STRIDE + i % SIDE;
                expected[at] = (i64::from(prediction.to_u16()) + i64::from(delta))
                    .clamp(0, i64::from(max)) as u16;
                out[at] = T::try_from_u16(expected[at] ^ 1).unwrap();
            }
            let id = format!("recon/residual_strided/{}bit/64x64", depth.bits());
            let descriptor = format!(
                r#"{{"version":1,"parity":true,"bit_depth":{},"shape":[{SIDE},{SIDE}],"source_stride":{SIDE},"destination_stride":{STRIDE},"destination_offset":{OFFSET},"output_guard":{max},"pixels_per_call":{samples}}}"#,
                depth.bits(),
            );
            let fixture = Fixture {
                workload_id: &id,
                descriptor: &descriptor,
                input_fingerprint: fingerprint(
                    prediction
                        .iter()
                        .flat_map(|x| x.to_u16().to_le_bytes())
                        .chain(residual.iter().flat_map(|x| x.to_le_bytes())),
                ),
                requested_policy: policy.as_str(),
                resolved_backend: resolved.name(),
                implementation: if T::u8_slice(&prediction).is_some() {
                    "residual.strided-byte"
                } else {
                    "residual.strided-word"
                },
                source: KernelSource::Composite,
                production_dispatch: true,
            };
            checked_case(
                &id,
                &fixture,
                &mut out,
                |out| {
                    add_block_residual_into_rows_with(
                        resolved.backend(),
                        black_box(&prediction),
                        black_box(&residual),
                        depth,
                        &mut out[OFFSET..],
                        STRIDE,
                        SIDE,
                        SIDE,
                    )
                },
                |out, result| {
                    result.unwrap();
                    assert!(out.iter().map(|x| x.to_u16()).eq(expected.iter().copied()));
                },
            );
        }

        let selection = crate::kernel_backend::policy_and_backend();
        case::<u8>(BitDepth::Eight, selection);
        case::<u16>(BitDepth::Ten, selection);
    }

    #[test]
    #[ignore = "isolated kernel timing"]
    fn kernel_timing_clip_add_bytes() {
        use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
        use splot_core::simd::{ResolvedBackend, SimdPolicy};
        use std::hint::black_box;

        fn lanes<const N: usize>((policy, host): (SimdPolicy, ResolvedBackend)) {
            let prediction: [u8; N] = std::array::from_fn(|i| (17 * i + 37) as u8);
            let residual: [i32; N] =
                std::array::from_fn(|i| [i32::MIN, -257, -11, 0, 29, 255, 701, i32::MAX][i % 8]);
            let expected: [u8; N] = std::array::from_fn(|i| {
                (i64::from(prediction[i]) + i64::from(residual[i])).clamp(0, 255) as u8
            });
            let id = format!("recon/clip_add_bytes/8bit/{N}");
            let descriptor = format!(
                r#"{{"version":1,"parity":true,"bit_depth":8,"pixels_per_call":{N},"output":"returned-array"}}"#
            );
            #[cfg(target_arch = "x86_64")]
            let avx2 = host.backend().avx2_token();
            #[cfg(not(target_arch = "x86_64"))]
            let avx2: Option<()> = None;
            splot_core::with_simd!(host.backend(), simd => {
                for (variant, token) in [("generic", None), ("native", avx2)] {
                    if variant == "native" && token.is_none() {
                        continue;
                    }
                    let source = if token.is_some() {
                        KernelSource::NativeSimd("avx2")
                    } else {
                        KernelSource::generic(host.backend().kind().as_str())
                    };
                    let label = format!("{id}/{variant}");
                    let implementation = format!(
                        "residual.clip-add-u8x{N}.{variant}.{}",
                        host.backend().kind()
                    );
                    let fixture = Fixture {
                        workload_id: &id,
                        descriptor: &descriptor,
                        input_fingerprint: fingerprint(prediction.into_iter().chain(
                            residual.iter().flat_map(|x| x.to_le_bytes()),
                        )),
                        requested_policy: policy.as_str(),
                        resolved_backend: host.name(),
                        implementation: &implementation,
                        source,
                        production_dispatch: false,
                    };
                    checked_case(
                        &label,
                        &fixture,
                        &mut (),
                        |()| {
                            clip_add_u8(
                                simd,
                                #[cfg(target_arch = "x86_64")]
                                token,
                                black_box(&prediction),
                                black_box(&residual),
                                255,
                            )
                        },
                        |(), output| assert_eq!(output, expected),
                    );
                }
            });
        }

        let selection = crate::kernel_backend::policy_and_backend();
        lanes::<8>(selection);
        lanes::<16>(selection);
    }
    use super::*;

    #[test]
    fn residual_add_u8_u16_constant_rows_and_validation() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let extremes = [
            i32::MIN,
            i32::MIN + 1,
            -70_000,
            -32_769,
            -256,
            256,
            32_768,
            i32::MAX,
        ];
        for len in 0..=40 {
            for max in [255, 200, 0] {
                let pred: Vec<u8> = (0..len).map(|_| next() as u8).collect();
                let res: Vec<i32> = (0..len)
                    .map(|_| {
                        if next() % 4 == 0 {
                            extremes[(next() % 8) as usize]
                        } else {
                            (next() % 701) as i32 - 350
                        }
                    })
                    .collect();
                let exp: Vec<u8> = pred
                    .iter()
                    .zip(&res)
                    .map(|(&p, &r)| i32::from(p).saturating_add(r).clamp(0, max) as u8)
                    .collect();
                let (mut out, mut ip) = (vec![0u8; len], pred.clone());
                add_residual_slice(crate::test_backend(), Some(&pred), &res, max, &mut out);
                add_residual_in_place_with(crate::test_backend(), &mut ip, &res, max);
                assert_eq!((out, ip), (exp.clone(), exp));
            }
        }
        for len in 1..=64usize {
            for bd in [BitDepth::Eight, BitDepth::Ten] {
                let max = i32::from(bd.max_sample());
                let pred: Vec<u16> = (0..len)
                    .map(|_| (next() % (max as u64 + 1)) as u16)
                    .collect();
                let res: Vec<i32> = (0..len)
                    .map(|i| match i % 8 {
                        0 => i32::MAX,
                        1 => i32::MIN,
                        _ => (next() as i32) >> (next() % 20) as i32,
                    })
                    .collect();
                let exp: Vec<u16> = pred
                    .iter()
                    .zip(&res)
                    .map(|(&p, &r)| i32::from(p).saturating_add(r).clamp(0, max) as u16)
                    .collect();
                let (mut out, mut ip) = (vec![0u16; len], pred.clone());
                add_residual_slice(crate::test_backend(), Some(&pred), &res, max, &mut out);
                add_residual_in_place_with(crate::test_backend(), &mut ip, &res, max);
                assert_eq!((out, ip), (exp.clone(), exp));
            }
        }
        for w in [1usize, 3, 4, 7, 8, 12, 16, 23, 32, 40, 64] {
            let (st, h) = (w + 3, 5);
            let span = 2 + (h - 2) * st + w;
            for res in [
                i32::MIN,
                -65_536,
                -300,
                -17,
                0,
                19,
                255,
                1023,
                65_536,
                i32::MAX,
            ] {
                let s8: Vec<u8> = (0..st * h).map(|i| (i * 37 % 256) as u8).collect();
                let (mut e8, mut g8) = (s8.clone(), s8);
                for (i, s) in e8.iter_mut().enumerate().skip(2) {
                    if (i - 2) % st < w && (i - 2) / st < h - 1 {
                        *s = i32::from(*s).saturating_add(res).clamp(0, 255) as u8;
                    }
                }
                add_constant_u8_rows_with(
                    crate::test_backend(),
                    &mut g8[..span],
                    (2, st, w, h),
                    res,
                );
                assert_eq!(g8, e8);
                for max in [1023u16, 4095, u16::MAX] {
                    let s16: Vec<u16> = (0..st * h)
                        .map(|i| ((i * 251 + 17) % (usize::from(max) + 1)) as u16)
                        .collect();
                    let (mut e16, mut g16) = (s16.clone(), s16);
                    for (i, s) in e16.iter_mut().enumerate().skip(2) {
                        if (i - 2) % st < w && (i - 2) / st < h - 1 {
                            *s = i32::from(*s).saturating_add(res).clamp(0, i32::from(max)) as u16;
                        }
                    }
                    add_constant_u16_rows_with(
                        crate::test_backend(),
                        &mut g16[..span],
                        (2, st, w, h),
                        res,
                        max,
                    );
                    assert_eq!(g16, e16);
                }
            }
        }
        let (mut o8, mut o16) = ([0u8; 4], [0u16; 2]);
        reconstruct_add_residual(
            &[100u8, 10, 250, 128],
            &[10, -50, 50, i32::MAX],
            BitDepth::Eight,
            &mut o8,
        )
        .unwrap();
        assert_eq!(o8, [110, 0, 255, 255]);
        reconstruct_add_residual(&[1000u16, 5], &[100, -50], BitDepth::Ten, &mut o16).unwrap();
        assert_eq!(o16, [1023, 0]);
        assert!(matches!(
            reconstruct_add_residual(&[0u8], &[0], BitDepth::Ten, &mut o8[..1]),
            Err(ReconError::SampleTypeUnsupportedBitDepth {
                sample_type: "u8",
                bit_depth: BitDepth::Ten
            })
        ));
        assert!(matches!(
            reconstruct_add_residual(&[0u8; 4], &[0; 4], BitDepth::Eight, &mut o8[..3]),
            Err(ReconError::BufferLengthMismatch {
                expected: 4,
                actual: 3
            })
        ));
        let mut o2 = [0u16; 2];
        assert!(matches!(
            reconstruct_add_residual(&[10u16, 300], &[0, -100], BitDepth::Eight, &mut o2),
            Err(ReconError::SampleValueUnsupportedStorage {
                sample_type: "prediction",
                value: 300,
                max: 255
            })
        ));
        assert_eq!(o2, [0, 0]);
    }
}
