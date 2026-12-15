// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::error::{len_err, ovf};
#[cfg(target_arch = "x86_64")]
use fearless_simd::Avx2;
#[cfg(target_arch = "aarch64")]
use fearless_simd::Neon;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
use fearless_simd::SimdFrom;
use fearless_simd::{Bytes, Simd, SimdBase, SimdWiden, i16x8, u8x16, u16x8};

/// Output columns 4..12 of the last block that `subpel_predict_12x12_bilinear_overlap_into_with` predicted, with the reference and geometry it read them at.
pub struct BilinearOverlapCarry<'a, T: ReconSample> {
    source: Option<(&'a [T], usize, [i32; 4])>,
    columns: [[u16; 8]; 12],
}

impl<T: ReconSample> Default for BilinearOverlapCarry<'_, T> {
    fn default() -> Self {
        Self {
            source: None,
            columns: [[0; 8]; 12],
        }
    }
}

/// Predicts an unscaled 12x12 bilinear block whose every tap lies inside both the clip bounds and the plane, so no sample is clamped, writing it at `stride` using caller-selected `backend`; returns `Ok(false)` without writing for any other block.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn subpel_predict_12x12_bilinear_overlap_into_with<'a, T: ReconSample>(
    backend: SimdBackend,
    reference: &PlaneSlice<'a, T>,
    params: &SubpelPredictParams,
    output: &mut [u16],
    stride: usize,
    carry: &mut BilinearOverlapCarry<'a, T>,
) -> Result<bool> {
    let Some((window, output, geometry, ref_stride, reuse)) =
        prepare_12x12_overlap(reference, params, output, stride, carry)?
    else {
        return Ok(false);
    };
    let [_, _, h_phase, v_phase] = geometry;
    let block = (window, ref_stride, output, stride, &mut carry.columns);
    splot_core::with_simd!(backend, simd => {
        if reuse {
            bilinear_12x12_block::<_, T, true>(simd, block, (h_phase, v_phase));
        } else {
            bilinear_12x12_block::<_, T, false>(simd, block, (h_phase, v_phase));
        }
    });
    carry.source = Some((reference.samples(), ref_stride, geometry));
    Ok(true)
}

#[inline]
#[expect(clippy::type_complexity)]
fn prepare_12x12_overlap<'a, 'o, T: ReconSample>(
    reference: &PlaneSlice<'a, T>,
    params: &SubpelPredictParams,
    output: &'o mut [u16],
    stride: usize,
    carry: &BilinearOverlapCarry<'a, T>,
) -> Result<Option<(&'a [T], &'o mut [u16], [i32; 4], usize, bool)>> {
    const SIZE: usize = 12;
    if params.interp != InterpolationFilter::Bilinear
        || params.step_x != 1 << SCALE_SUBPEL_BITS
        || params.step_y != 1 << SCALE_SUBPEL_BITS
        || params.w != SIZE
        || params.h != SIZE
        || stride < SIZE
    {
        return Ok(None);
    }
    let x0 = params.start_x >> SCALE_SUBPEL_BITS;
    let y0 = params.start_y >> SCALE_SUBPEL_BITS;
    if x0 < params.first_x.max(0)
        || y0 < params.first_y.max(0)
        || x0 + SIZE as i32 > params.last_x.min(reference.width() as i32 - 1)
        || y0 + SIZE as i32 > params.last_y.min(reference.readable_rows() as i32 - 1)
    {
        return Ok(None);
    }
    let needed = stride
        .checked_mul(SIZE - 1)
        .and_then(|rows| rows.checked_add(SIZE))
        .ok_or(ovf("12x12 bilinear overlap output length"))?;
    if output.len() < needed {
        return Err(len_err(needed, output.len()));
    }
    let output = &mut output[..needed];
    let h_phase = (params.start_x >> 6) & SUBPEL_MASK;
    let v_phase = (params.start_y >> 6) & SUBPEL_MASK;
    let geometry = [x0, y0, h_phase, v_phase];
    let (x0, y0) = (x0 as usize, y0 as usize);
    let ref_stride = reference.stride_samples();
    let origin = y0 * ref_stride + x0;
    let Some(window) = reference
        .samples()
        .get(origin..origin + SIZE * ref_stride + SIZE + 1)
    else {
        return Ok(None);
    };
    let reuse = carry
        .source
        .is_some_and(|(samples, carry_stride, [x, y, h, v])| {
            samples.as_ptr() == reference.samples().as_ptr()
                && carry_stride == ref_stride
                && [x + 8, y, h, v] == geometry
        });
    Ok(Some((window, output, geometry, ref_stride, reuse)))
}

pub(super) type Block12x12<'s, T> = (&'s [T], usize, &'s mut [u16], usize, &'s mut [[u16; 8]; 12]);

#[expect(clippy::inline_always)]
#[inline(always)]
pub(super) fn bilinear_12x12_block<S: Simd, T: ReconSample, const REUSE: bool>(
    simd: S,
    block: Block12x12<'_, T>,
    (h_phase, v_phase): (i32, i32),
) {
    let lanes = |line: &[T], col: usize| sample_lanes(simd, line, col);
    let (left_weight, right_weight) = (16 - h_phase as u16, h_phase as u16);
    let horizontal = |line: &[T], col: usize| {
        #[cfg(target_arch = "x86_64")]
        if let Some(avx2) = simd.level().as_avx2()
            && let Some(src) =
                T::u8_slice(line).and_then(|bytes| bytes.get(col..)?.first_chunk::<9>())
        {
            return u16x8::load_array(
                simd,
                byte_pair(avx2, src, (left_weight | (right_weight << 8)) as i16),
            );
        }
        lanes(line, col) * left_weight + lanes(line, col + 1) * right_weight
    };
    let (top_weight, bottom_weight) = (16 - v_phase as u16, v_phase as u16);
    let round = |sum: u16x8<S>| {
        #[cfg(target_arch = "x86_64")]
        if let Some(avx2) = simd.level().as_avx2() {
            return u16x8::load_array(simd, round_q4(avx2, sum.to_array()));
        }
        (sum + 8) >> 4
    };
    match (h_phase, v_phase) {
        (0, 0) => bilinear_12x12_rows::<S, T, REUSE>(block, lanes, |top, _| top),
        (_, 0) => bilinear_12x12_rows::<S, T, REUSE>(block, horizontal, |top, _| round(top)),
        (0, _) => bilinear_12x12_rows::<S, T, REUSE>(block, lanes, |top, bottom| {
            round(top * top_weight + bottom * bottom_weight)
        }),
        _ => bilinear_12x12_rows::<S, T, REUSE>(block, horizontal, |top, bottom| {
            bilinear_blend_rows::<S, T>(top, bottom, v_phase as u16)
        }),
    }
}

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    #[inline]
    fn byte_pair(avx2: Avx2, src: &[u8; 9], weights: i16) -> [u16; 8] {
        use core::arch::x86_64::{
            _mm_cvtsi64_si128, _mm_maddubs_epi16, _mm_set1_epi16, _mm_unpacklo_epi8,
        };
        let load = |bytes| _mm_cvtsi64_si128(i64::from_le_bytes(bytes));
        let left = load(src.as_chunks::<8>().0[0]);
        let right = load(src.as_rchunks::<8>().1[0]);
        let pairs = _mm_unpacklo_epi8(left, right);
        u16x8::<Avx2>::simd_from(avx2, _mm_maddubs_epi16(pairs, _mm_set1_epi16(weights))).to_array()
    }
);

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    #[inline]
    fn round_q4(avx2: Avx2, sum: [u16; 8]) -> [u16; 8] {
        use core::arch::x86_64::{_mm_mulhrs_epi16, _mm_set1_epi16};
        let x = u16x8::load_array(avx2, sum).into();
        u16x8::<Avx2>::simd_from(avx2, _mm_mulhrs_epi16(x, _mm_set1_epi16(1 << 11))).to_array()
    }
);

/// `Round2(top * (16 - v) + bottom * v, 8)` of two horizontal bilinear rows of `T` samples, in 16-bit lanes.
#[doc(hidden)]
#[expect(clippy::inline_always)]
#[inline(always)]
pub fn bilinear_blend_rows<S: Simd, T: ReconSample>(
    top: u16x8<S>,
    bottom: u16x8<S>,
    v: u16,
) -> u16x8<S> {
    if u8::try_from(T::MAX_VALUE).is_ok() {
        return (top * (16 - v) + bottom * v + 128) >> 8;
    }
    const { assert!(16 * BitDepth::Ten.max_sample() as i32 <= i16::MAX as i32 / 2) };
    #[cfg(target_arch = "aarch64")]
    if let Some(neon) = top.simd.level().as_neon() {
        let blended = neon_blend_rows(neon, top.to_array(), bottom.to_array(), v);
        return u16x8::load_array(top.simd, blended);
    }
    word_blend_rows(top, bottom, v)
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn word_blend_rows<S: Simd>(top: u16x8<S>, bottom: u16x8<S>, v: u16) -> u16x8<S> {
    let simd = top.simd;
    #[cfg(target_arch = "x86_64")]
    if simd.level().as_avx2().is_some() {
        let delta = (bottom - top).bitcast::<i16x8<S>>();
        let (lo, hi) = simd.widening_mul_i16x8(delta + delta, i16x8::splat(simd, (v << 11) as i16));
        let scaled = simd.narrow_i32x4(lo >> 16, hi >> 16).bitcast::<u16x8<S>>();
        return (top + scaled + 8) >> 4;
    }
    let weights = simd.zip_low_i16x8(
        i16x8::splat(simd, 16 - v as i16),
        i16x8::splat(simd, v as i16),
    );
    let (a, b) = simd.interleave_i16x8(top.bitcast(), bottom.bitcast());
    let blend = |pair| (simd.pairwise_dot_product_i16x8(pair, weights) + 128) >> 8;
    simd.saturating_narrow_i32x4(blend(a), blend(b)).bitcast()
}

#[cfg(target_arch = "aarch64")]
fearless_simd::kernel!(
    #[inline(always)]
    fn neon_blend_rows(neon: Neon, top: [u16; 8], bottom: [u16; 8], v: u16) -> [u16; 8] {
        use core::arch::aarch64::{
            vaddq_u16, vqdmulhq_n_s16, vreinterpretq_s16_u16, vreinterpretq_u16_s16, vrshrq_n_u16,
            vsubq_u16,
        };
        let top = u16x8::load_array(neon, top).into();
        let delta = vreinterpretq_s16_u16(vsubq_u16(u16x8::load_array(neon, bottom).into(), top));
        let scaled = vreinterpretq_u16_s16(vqdmulhq_n_s16(delta, (v << 11) as i16));
        u16x8::<Neon>::simd_from(neon, vrshrq_n_u16::<4>(vaddq_u16(top, scaled))).to_array()
    }
);

#[expect(clippy::inline_always)]
#[inline(always)]
fn sample_lanes<S: Simd, T: ReconSample>(simd: S, line: &[T], col: usize) -> u16x8<S> {
    if let Some(lanes) = T::u16_slice(line).and_then(|line| line.get(col..)?.first_chunk::<8>()) {
        return u16x8::load_array_ref(simd, lanes);
    }
    if let Some(bytes) = T::u8_slice(line).and_then(|line| line.get(col..)?.first_chunk::<8>()) {
        let mut padded = [0u8; 16];
        padded[..8].copy_from_slice(bytes); // splot-copy-ok: zero-extend eight byte samples into a 16-byte SIMD load
        return u8x16::load_array(simd, padded).widen().0;
    }
    u16x8::splat(simd, 0)
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn bilinear_12x12_rows<S: Simd, T: ReconSample, const REUSE: bool>(
    (window, ref_stride, output, stride, columns): Block12x12<'_, T>,
    horizontal: impl Fn(&[T], usize) -> u16x8<S>,
    vertical: impl Fn(u16x8<S>, u16x8<S>) -> u16x8<S>,
) {
    let line = |row: usize| &window[row * ref_stride..row * ref_stride + 13];
    let mut top = [horizontal(line(0), 0), horizontal(line(0), 4)];
    for (row, carried) in columns.iter_mut().enumerate() {
        let source = line(row + 1);
        let bottom = [horizontal(source, 0), horizontal(source, 4)];
        let output = &mut output[row * stride..row * stride + 12];
        if REUSE {
            output[..4].copy_from_slice(&carried[4..]); // splot-copy-ok: the left neighbour's last four filtered columns
        } else if let Some(left) = output.first_chunk_mut::<8>() {
            vertical(top[0], bottom[0]).store_array(left);
        }
        let right = vertical(top[1], bottom[1]).to_array();
        if let Some(slot) = output.last_chunk_mut::<8>() {
            *slot = right;
        }
        *carried = right;
        top = bottom;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use subpel_predict_12x12_bilinear_overlap_into_with as overlap;

    #[test]
    fn blended_rows_and_12x12_overlap_match_oracle() {
        fn check_blend<S: Simd, T: ReconSample>(simd: S, max: u16) {
            let mut st = 0x9e37_79b9_u32;
            let mut rnd = || {
                st ^= st << 13;
                st ^= st >> 17;
                st ^= st << 5;
                (st % (u32::from(max) + 1)) as u16
            };
            let alt = core::array::from_fn(|i| max * u16::from(i % 2 == 0));
            let bots = [[0; 8], [max; 8], alt, core::array::from_fn(|_| rnd())];
            for vp in 0..16u16 {
                for top in [0, 15, max / 2, max - 1, max] {
                    for bot in bots {
                        let got = bilinear_blend_rows::<_, T>(
                            u16x8::splat(simd, top),
                            u16x8::load_array(simd, bot),
                            vp,
                        );
                        let exp = bot.map(|bv| {
                            ((u32::from(top) * u32::from(16 - vp)
                                + u32::from(bv) * u32::from(vp)
                                + 128)
                                >> 8) as u16
                        });
                        assert_eq!(got.to_array(), exp);
                    }
                }
            }
        }
        splot_core::with_simd!(crate::test_backend(), simd => {
            check_blend::<_, u8>(simd, 16 * 255);
            check_blend::<_, u16>(simd, 16 * 1023);
        });
        let be = crate::test_backend();
        let mut seed = 0x9e37_79b9_7f4a_7c15;
        let wide: Vec<u16> = (0..1920)
            .map(|i| match (i + 5 * (i / 48)) % 16 {
                0..=3 => 0,
                4..=7 => 1023,
                8..=11 => 1023 * (i % 2) as u16,
                _ => (crate::lcg_next(&mut seed) % 1024) as u16,
            })
            .collect();
        let narrow: Vec<u8> = wide.iter().map(|&sv| (sv >> 2) as u8).collect();
        check_12x12(be, &wide, BitDepth::Ten);
        check_12x12(be, &narrow, BitDepth::Eight);
    }

    fn check_12x12<T: ReconSample>(be: SimdBackend, samples: &[T], bd: BitDepth) {
        let view = PlaneSlice::from_published_strided(samples, 48, 40, 40, 30).unwrap();
        let at = |px: i32, py: i32, hp: i32, vp: i32| SubpelPredictParams {
            interp: InterpolationFilter::Bilinear,
            w: 12,
            h: 12,
            start_x: ((px - 2) << 10) + (hp << 6),
            start_y: ((py - 2) << 10) + (vp << 6),
            step_x: 1024,
            step_y: 1024,
            first_x: (px - 3).max(0),
            first_y: (py - 3).max(0),
            last_x: px + 11,
            last_y: py + 11,
            bit_depth: bd,
        };
        let (mut out, mut carry, mut exp) = (
            vec![0u16; 188],
            BilinearOverlapCarry::default(),
            vec![0; 144],
        );
        let flat = |buf: &[u16]| -> Vec<u16> {
            (0..12)
                .flat_map(|row| buf[row * 16..][..12].iter().copied())
                .collect()
        };
        for h in 0..16 {
            for v in 0..16 {
                for x in [7, 15] {
                    let p = at(x, 8, h, v);
                    assert!(overlap(be, &view, &p, &mut out, 16, &mut carry).unwrap());
                    for (i, &actual) in flat(&out).iter().enumerate() {
                        let j = (6 + i / 12) * 48 + x as usize - 2 + i % 12;
                        let row = |k: usize| {
                            i32::from(samples[k].to_u16()) * (16 - h)
                                + i32::from(samples[k + 1].to_u16()) * h
                        };
                        let expected = (row(j) * (16 - v) + row(j + 48) * v + 128) >> 8;
                        assert_eq!(i32::from(actual), expected, "x={x} h={h} v={v} sample={i}");
                    }
                }
            }
        }
        assert!(overlap(be, &view, &at(7, 8, 5, 9), &mut out, 16, &mut carry).unwrap());
        assert!(
            overlap(
                be,
                &view,
                &at(15, 8, 5, 9),
                &mut out,
                usize::MAX / 11 + 1,
                &mut carry
            )
            .is_err()
        );
        assert!(overlap(be, &view, &at(15, 8, 5, 9), &mut out[1..], 16, &mut carry).is_err());
        assert!(!overlap(be, &view, &at(-1, 8, 5, 9), &mut out, 16, &mut carry).unwrap());
        subpel_predict_block_into_with(be, &view, &at(15, 8, 5, 9), &mut exp).unwrap();
        for poison in [false, true] {
            let mut cur = BilinearOverlapCarry::default();
            assert!(overlap(be, &view, &at(7, 8, 5, 9), &mut out, 16, &mut cur).unwrap());
            if poison {
                cur.columns = [[u16::MAX; 8]; 12];
            }
            assert!(overlap(be, &view, &at(15, 8, 5, 9), &mut out, 16, &mut cur).unwrap());
            assert_eq!(flat(&out) == exp, !poison);
        }
        carry.columns = [[u16::MAX; 8]; 12];
        for prm in [at(15, 9, 5, 9), at(11, 8, 5, 9), at(15, 8, 6, 9)] {
            subpel_predict_block_into_with(be, &view, &prm, &mut exp).unwrap();
            assert!(overlap(be, &view, &prm, &mut out, 16, &mut carry).unwrap());
            assert_eq!(flat(&out), exp);
        }
    }
}

#[cfg(test)]
#[path = "tip_overlap/registered.rs"]
mod registered;
