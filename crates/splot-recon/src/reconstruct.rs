// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.14.3 reconstruct residual-addition step.

use fearless_simd::{
    Bytes as _, Simd, SimdBase as _, SimdInt as _, SimdNarrow as _, SimdWiden as _, i16x16, i32x4,
    i32x8, u8x16, u8x32, u16x8, u16x16, u32x4, u32x8, u64x2,
};

use splot_core::simd::SimdBackend;

use crate::intra_dc_math::validate_sample_type;
use crate::{BitDepth, ReconError, ReconSample, Result};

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
        return Err(crate::error::len_err(prediction.len(), actual));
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
        splot_core::with_simd!(backend, simd => add_residual_u16_lanes(simd, pred, residual, max, out));
    } else if let Some(out) = T::u8_slice_mut(out) {
        let pred = prediction.and_then(T::u8_slice);
        splot_core::with_simd!(backend, simd => add_residual_u8_lanes(simd, pred, residual, max, out));
    }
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
        ($simd:expr, $samples:expr, $lanes:literal, $kernel:ident) => {{
            let add = |src: &[i32], dst: &mut [_]| $kernel($simd, None, src, max, dst);
            let width = width.min(source_stride << width_shift);
            if width_shift == 0 {
                for row in 0..height {
                    let src = &residual[(row >> height_shift) * source_stride..][..width];
                    let start = base + row * stride;
                    let dst = &mut $samples[start..start + width];
                    match width {
                        4 => add(&src[..4], &mut dst[..4]),
                        8 if $lanes == 16 => add(&src[..8], &mut dst[..8]),
                        12 => add(&src[..12], &mut dst[..12]),
                        16 => add(&src[..16], &mut dst[..16]),
                        32 if $lanes == 16 => add(&src[..32], &mut dst[..32]),
                        _ if $lanes == 8 => {
                            let (full, tail) = dst.as_chunks_mut::<$lanes>();
                            let (groups, rest) = src.as_chunks::<$lanes>();
                            for (out, input) in full.iter_mut().zip(groups) {
                                add(input, out);
                            }
                            if !tail.is_empty() {
                                add(rest, tail);
                            }
                        }
                        _ => add(src, dst),
                    }
                }
                return;
            }
            let expand = |input: &[i32; $lanes / 2]| {
                let mut lanes = [0; $lanes];
                crate::inverse_transform_2d_outer::duplicate_columns_lanes($simd, input, &mut lanes);
                lanes
            };
            for row in 0..height {
                let src = &residual[(row >> height_shift) * source_stride..][..source_stride];
                let start = base + row * stride;
                let dst = &mut $samples[start..start + width];
                let (full, tail) = dst.as_chunks_mut::<$lanes>();
                let mut groups = src.as_chunks::<{ $lanes / 2 }>().0.iter();
                for (out, input) in full.iter_mut().zip(&mut groups) {
                    add(&expand(input), out);
                }
                if !tail.is_empty() && let Some(input) = groups.next() {
                    let lanes = expand(input);
                    if tail.len() > $lanes / 2 && !tail.len().is_multiple_of(4) {
                        let mut pred = [0; $lanes];
                        let half = $lanes / 2;
                        let end = tail.len() - half;
                        pred[..half].copy_from_slice(&tail[..half]); // splot-copy-ok: padded lane group
                        pred[end..tail.len()].copy_from_slice(&tail[end..]); // splot-copy-ok: padded lane group
                        add(&lanes, &mut pred);
                        tail[..half].copy_from_slice(&pred[..half]); // splot-copy-ok: clipped lane group
                        tail[end..].copy_from_slice(&pred[end..end + half]); // splot-copy-ok: clipped lane group
                    } else {
                        add(&lanes[..tail.len()], tail);
                    }
                }
            }
        }};
    }
    if let Some(samples) = T::u16_slice_mut(samples) {
        splot_core::with_simd!(backend, simd => run_rows!(simd, samples, 8, add_residual_u16_lanes));
    } else if let Some(samples) = T::u8_slice_mut(samples) {
        splot_core::with_simd!(backend, simd => run_rows!(simd, samples, 16, add_residual_u8_lanes));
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
                let value = clip_add_u8(simd, pred, res, max);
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
        let sum = clip_add_u8(simd, &pred, &res, max);
        out[done..len].copy_from_slice(&sum[..n]); // splot-copy-ok: the group's own lanes
    }
}

#[inline]
pub(crate) fn add_constant_u8_rows_with_kernels(
    backend: SimdBackend,
    kernels: crate::KernelSelection,
    samples: &mut [u8],
    geometry: (usize, usize, usize, usize),
    residual: i32,
) {
    #[cfg(not(target_arch = "x86_64"))]
    let _ = kernels;
    #[cfg(target_arch = "x86_64")]
    if geometry.2 >= 64
        && geometry.2.is_multiple_of(64)
        && let Some(v4) = kernels.avx512_v4()
        && crate::avx512_v4::add_constant_u8_rows(v4, samples, geometry, residual)
    {
        return;
    }
    add_constant_u8_rows_with(backend, samples, geometry, residual);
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
        if geometry.2 >= 32 {
            let (plus, minus) = (u8x32::splat(simd, plus), u8x32::splat(simd, minus));
            add_constant_rows::<u8, 32>(samples, geometry, |v| {
                let v = simd.saturating_add_u8x32(u8x32::load_array(simd, v), plus);
                simd.saturating_sub_u8x32(v, minus).into()
            });
        } else {
            let (plus, minus) = (u8x16::splat(simd, plus), u8x16::splat(simd, minus));
            add_constant_rows::<u8, 16>(samples, geometry, |v| {
                let v = simd.saturating_add_u8x16(u8x16::load_array(simd, v), plus);
                simd.saturating_sub_u8x16(v, minus).into()
            });
        }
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
        if geometry.2 >= 16 {
            let (plus, minus, max) = (
                u16x16::splat(simd, plus),
                u16x16::splat(simd, minus),
                u16x16::splat(simd, max_sample),
            );
            add_constant_rows::<u16, 16>(samples, geometry, |v| {
                let v = simd.saturating_add_u16x16(u16x16::load_array(simd, v), plus);
                simd.min_u16x16(simd.saturating_sub_u16x16(v, minus), max).into()
            });
        } else {
            let (plus, minus, max) = (
                u16x8::splat(simd, plus),
                u16x8::splat(simd, minus),
                u16x8::splat(simd, max_sample),
            );
            add_constant_rows::<u16, 8>(samples, geometry, |v| {
                let v = simd.saturating_add_u16x8(u16x8::load_array(simd, v), plus);
                simd.min_u16x8(simd.saturating_sub_u16x8(v, minus), max).into()
            });
        }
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
    prediction: &[u8; LANES],
    residual: &[i32; LANES],
    max: i32,
) -> [u8; LANES] {
    let (pred, res) = (&prediction[..], &residual[..]);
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
    let sum = clip_add_words(simd, pred, res, max).to_array();
    let mut out = [0u16; LANES];
    out.copy_from_slice(&sum[..LANES]); // splot-copy-ok: one residual lane group
    out
}

#[inline]
fn clip_add_words<S: Simd>(simd: S, pred: u16x8<S>, res: i32x8<S>, max: i32) -> u16x8<S> {
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = simd.level().as_avx2() {
        use core::arch::x86_64::*;
        use fearless_simd::SimdInto;
        fearless_simd::kernel!(
            /// Bound positive residuals before addition. A nonnegative prediction cannot undo clipping.
            #[inline]
            fn add_words(_t: Avx2, pred: __m128i, res: __m256i, max: i32) -> __m128i {
                let delta = _mm256_min_epi32(res, _mm256_set1_epi32(max));
                let sum = _mm256_add_epi32(_mm256_cvtepu16_epi32(pred), delta);
                let words = _mm_packus_epi32(
                    _mm256_castsi256_si128(sum),
                    _mm256_extracti128_si256::<1>(sum),
                );
                _mm_min_epu16(words, _mm_set1_epi16(max as i16))
            }
        );
        return add_words(t, pred.into(), res.into(), max).simd_into(simd);
    }
    let (lo, hi) = pred.widen();
    let pred: i32x8<S> = simd.combine_u32x4(lo, hi).bitcast();
    let sum = pred
        .saturating_add(res)
        .max(i32x8::splat(simd, 0))
        .min(i32x8::splat(simd, max))
        .bitcast::<u32x8<S>>();
    simd.split_u16x16(sum.narrow(sum)).0
}

#[cfg(test)]
mod tests {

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
            splot_core::with_simd!(host.backend(), simd => {
                {
                    let label = format!("{id}/generic");
                    let implementation = format!(
                        "residual.clip-add-u8x{N}.generic.{}",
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
                        source: KernelSource::generic(host.backend().kind().as_str()),
                        production_dispatch: false,
                    };
                    checked_case(
                        &label,
                        &fixture,
                        &mut (),
                        |()| {
                            clip_add_u8(
                                simd,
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
        fn check_slice<T: ReconSample + core::fmt::Debug + PartialEq>(
            len: usize,
            pat: u8,
            max: i32,
            res: &[i32],
            st: &mut u64,
        ) {
            let b = crate::test_backend();
            let pred: Vec<T> = (0..len)
                .map(|i| {
                    let v = match pat {
                        0 => 0,
                        1 => max as u16,
                        2 => (max as u16) * u16::from(i & 1 != 0),
                        _ => (crate::lcg_next(st) % (max as u64 + 1)) as u16,
                    };
                    T::try_from_u16(v).unwrap()
                })
                .collect();
            let add = |p: &T, r: i32| {
                T::try_from_u16(i32::from(p.to_u16()).saturating_add(r).clamp(0, max) as u16)
                    .unwrap()
            };
            let exp: Vec<T> = pred.iter().zip(res).map(|(p, &r)| add(p, r)).collect();
            let (mut out, mut ip) = (vec![T::default(); len], pred.clone());
            add_residual_slice(b, Some(&pred), res, max, &mut out);
            add_residual_slice(b, None, res, max, &mut ip);
            assert_eq!((&out, &ip), (&exp, &exp));
            if len == 64 {
                for width in [1, 4, 8, 12, 15, 16, 31, 32, 40, 63, 64] {
                    for shift in [0, 1] {
                        let mut dst = pred.repeat(2);
                        let mut want = dst.clone();
                        for row in want.chunks_exact_mut(len) {
                            for (i, p) in row[..width].iter_mut().enumerate() {
                                *p = add(p, res[i >> shift]);
                            }
                        }
                        add_residual_rows_in_place_with(
                            b,
                            &mut dst,
                            0,
                            len,
                            width,
                            2,
                            res,
                            len >> shift,
                            shift,
                            1,
                            max,
                        );
                        assert_eq!(dst, want);
                    }
                }
            }
        }

        let b = crate::test_backend();
        let mut st = 0x9e37_79b9_7f4a_7c15u64;
        let extremes = [i32::MIN, -70_000, -256, 0, 256, 32_768, i32::MAX];
        for len in [0usize, 1, 3, 4, 7, 8, 9, 15, 16, 17, 31, 32, 33, 64] {
            for pat in 0..4u8 {
                let res: Vec<i32> = (0..len)
                    .map(|i| {
                        if i % 8 == 0 {
                            extremes[(i / 8) % extremes.len()]
                        } else {
                            (crate::lcg_next(&mut st) % 701) as i32 - 350
                        }
                    })
                    .collect();
                for max in [255, 0] {
                    check_slice::<u8>(len, pat, max, &res, &mut st);
                }
                for max in [255, 1023] {
                    check_slice::<u16>(len, pat, max, &res, &mut st);
                }
            }
        }
        for wid in [1usize, 3, 4, 8, 16, 23, 32, 64] {
            let (st_w, hgt) = (wid + 3, 5);
            let span = 2 + (hgt - 2) * st_w + wid;
            let apply = |buf: &mut [u16], max: i32, res: i32| {
                for (idx, val) in buf.iter_mut().enumerate().skip(2) {
                    if (idx - 2) % st_w < wid && (idx - 2) / st_w < hgt - 1 {
                        *val = i32::from(*val).saturating_add(res).clamp(0, max) as u16;
                    }
                }
            };
            for res in [i32::MIN, -300, 0, 19, 1023, i32::MAX] {
                let mut e8: Vec<u16> = (0..st_w * hgt).map(|i| (i * 37 % 256) as u16).collect();
                let mut g8: Vec<u8> = e8.iter().map(|&v| v as u8).collect();
                apply(&mut e8, 255, res);
                add_constant_u8_rows_with(b, &mut g8[..span], (2, st_w, wid, hgt), res);
                assert!(g8.iter().map(|&v| u16::from(v)).eq(e8));

                let mut e16: Vec<u16> = (0..st_w * hgt)
                    .map(|i| ((i * 251 + 17) % 1024) as u16)
                    .collect();
                let mut g16 = e16.clone();
                apply(&mut e16, 1023, res);
                add_constant_u16_rows_with(b, &mut g16[..span], (2, st_w, wid, hgt), res, 1023);
                assert_eq!(g16, e16);
            }
        }
        let (mut o8, mut o16, mut o2) = ([0u8; 4], [0u16; 2], [0u16; 2]);
        reconstruct_add_residual_with(
            b,
            &[100u8, 10, 250, 128],
            &[10, -50, 50, i32::MAX],
            BitDepth::Eight,
            &mut o8,
        )
        .unwrap();
        reconstruct_add_residual_with(b, &[1000u16, 5], &[100, -50], BitDepth::Ten, &mut o16)
            .unwrap();
        assert_eq!((o8, o16), ([110, 0, 255, 255], [1023, 0]));
        assert!(matches!(
            reconstruct_add_residual_with(b, &[0u8], &[0], BitDepth::Ten, &mut o8[..1]),
            Err(ReconError::SampleTypeUnsupportedBitDepth {
                sample_type: "u8",
                bit_depth: BitDepth::Ten
            })
        ));
        assert!(matches!(
            reconstruct_add_residual_with(b, &[0u8; 4], &[0; 4], BitDepth::Eight, &mut o8[..3]),
            Err(ReconError::BufferLengthMismatch {
                expected: 4,
                actual: 3
            })
        ));
        assert!(matches!(
            reconstruct_add_residual_with(b, &[10u16, 300], &[0, -100], BitDepth::Eight, &mut o2),
            Err(ReconError::SampleValueUnsupportedStorage {
                sample_type: "prediction",
                value: 300,
                max: 255
            })
        ));
        assert_eq!(o2, [0, 0]);
    }
}
