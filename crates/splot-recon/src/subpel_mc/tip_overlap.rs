// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
#[cfg(target_arch = "x86_64")]
use fearless_simd::{Avx2, SimdFrom};
use fearless_simd::{Bytes, Simd, prelude::*, u16x8, u16x16};
#[cfg(target_arch = "aarch64")]
use fearless_simd::{Neon, SimdFrom};

/// Output columns 4..12 from [`refinemv_window_centre_with`]. The exact source span identifies the start and row stride.
#[derive(Default)]
pub struct BilinearOverlapCarry<'a, T: ReconSample> {
    source: Option<(&'a [T], [i32; 2])>,
    columns: [[u16; 8]; 12],
}

/// Predicts the 12x12 centre of the 16x16 § 7.13.3.6 search `window` at `start` in 1/16 samples using caller-selected `backend`, or returns `false` without writing when the plane lacks a sample it reads.
#[inline]
pub fn refinemv_window_centre_with<'a, T: ReconSample>(
    backend: SimdBackend,
    plane: &SearchPlane<'a, T>,
    start: [i32; 2],
    window: &mut [u16],
    carry: &mut BilinearOverlapCarry<'a, T>,
) -> bool {
    const SIZE: usize = 12;
    const STRIDE: usize = 16;
    let [x, y] = start.map(|start| (start >> 4) + 2);
    if x < 0 || y < 0 || x + SIZE as i32 >= plane.end[0] || y + SIZE as i32 >= plane.end[1] {
        return false;
    }
    let (samples, stride) = (plane.view.samples(), plane.view.stride_samples());
    let (Some(source), Some(output)) = (
        if cfg!(target_pointer_width = "64") && u32::try_from(stride).is_ok() {
            let origin = y as usize * stride + x as usize;
            samples.get(origin..origin + SIZE * stride + SIZE + 1)
        } else {
            checked_source(samples, stride, x as usize, y as usize, SIZE)
        },
        window.get_mut(2 * STRIDE + 2..(SIZE + 2) * STRIDE - 2),
    ) else {
        return false;
    };
    let phase = start.map(|start| start & SUBPEL_MASK);
    let reuse = carry.source.is_some_and(|(previous, p)| {
        previous.as_ptr().wrapping_add(8) == source.as_ptr()
            && previous.len() == source.len()
            && p == phase
    });
    let block = (source, stride, output, STRIDE, &mut carry.columns);
    splot_core::with_simd!(backend, simd => if reuse {
        bilinear_12x12_block::<_, T, true>(simd, block, phase);
    } else {
        bilinear_12x12_block::<_, T, false>(simd, block, phase);
    });
    carry.source = Some((source, phase));
    true
}

pub(super) type Block12x12<'s, T> = (&'s [T], usize, &'s mut [u16], usize, &'s mut [[u16; 8]; 12]);

#[cold]
#[inline(never)]
fn checked_source<T>(samples: &[T], st: usize, x: usize, y: usize, n: usize) -> Option<&[T]> {
    let origin = y.checked_mul(st)?.checked_add(x)?;
    samples.get(origin..origin.checked_add(n.checked_mul(st)?.checked_add(n + 1)?)?)
}

#[inline(always)]
pub(super) fn bilinear_12x12_block<S: Simd, T: ReconSample, const REUSE: bool>(
    simd: S,
    block: Block12x12<'_, T>,
    [h_phase, v_phase]: [i32; 2],
) {
    let lanes = {
        #[inline(always)]
        |line: &[T], col: usize| sample_lanes(simd, line, col)
    };
    let (left_weight, right_weight) = (16 - h_phase as u16, h_phase as u16);
    let horizontal = |line: &[T], col: usize| {
        #[cfg(target_arch = "x86_64")]
        if let Some(avx2) = simd.level().as_avx2()
            && let Some(src) = T::u8_slice(line).and_then(|b| b.get(col..)?.first_chunk())
        {
            let hw = (left_weight | (right_weight << 8)) as i16;
            return u16x8::load_array(simd, byte_pair(avx2, src, hw));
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
fearless_simd::kernel! {
    #[inline]
    fn byte_pair(avx2: Avx2, src: &[u8; 9], weights: i16) -> [u16; 8] {
        use core::arch::x86_64::{_mm_cvtsi64_si128, _mm_maddubs_epi16, _mm_set1_epi16, _mm_unpacklo_epi8};
        let load = |bytes| _mm_cvtsi64_si128(i64::from_le_bytes(bytes));
        let pairs = _mm_unpacklo_epi8(load(src.as_chunks::<8>().0[0]), load(src.as_rchunks::<8>().1[0]));
        u16x8::<Avx2>::simd_from(avx2, _mm_maddubs_epi16(pairs, _mm_set1_epi16(weights))).to_array()
    }
}

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel! {
    #[inline]
    fn round_q4(avx2: Avx2, sum: [u16; 8]) -> [u16; 8] {
        use core::arch::x86_64::{_mm_mulhrs_epi16, _mm_set1_epi16};
        let x = u16x8::load_array(avx2, sum).into();
        u16x8::<Avx2>::simd_from(avx2, _mm_mulhrs_epi16(x, _mm_set1_epi16(1 << 11))).to_array()
    }
}

/// `Round2(top * (16 - v) + bottom * v, 8)` of two horizontal bilinear rows of `T` samples, in 16-bit lanes.
#[inline(always)]
pub(super) fn bilinear_blend_rows<S: Simd, T: ReconSample>(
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
    blend_words8(top, bottom, v)
}

/// The high words of `2 * delta * (v << 11)` give `floor(delta * v / 16)`.
#[inline(always)]
fn blend_words8<S: Simd>(top: u16x8<S>, bottom: u16x8<S>, v: u16) -> u16x8<S> {
    let delta = bottom - top;
    let (lo, hi) = (delta + delta).cast_signed().widening_mul((v << 11) as i16);
    let (lo, hi) = (lo.bitcast::<u16x8<S>>(), hi.bitcast::<u16x8<S>>());
    (top + lo.unzip_high(hi) + 8) >> 4
}

#[inline(always)]
pub(super) fn blend_word_rows<S: Simd>(top: u16x16<S>, bottom: u16x16<S>, v: u16) -> u16x16<S> {
    let (top, bottom) = (top.split(), bottom.split());
    let low = bilinear_blend_rows::<S, u16>(top.0, bottom.0, v);
    low.combine(bilinear_blend_rows::<S, u16>(top.1, bottom.1, v))
}

#[cfg(target_arch = "aarch64")]
fearless_simd::kernel! {
    #[inline(always)]
    fn neon_blend_rows(neon: Neon, top: [u16; 8], bottom: [u16; 8], v: u16) -> [u16; 8] {
        use core::arch::aarch64::{vaddq_u16, vqdmulhq_n_s16, vreinterpretq_s16_u16, vreinterpretq_u16_s16, vrshrq_n_u16, vsubq_u16};
        let top = u16x8::load_array(neon, top).into();
        let delta = vreinterpretq_s16_u16(vsubq_u16(u16x8::load_array(neon, bottom).into(), top));
        let scaled = vreinterpretq_u16_s16(vqdmulhq_n_s16(delta, (v << 11) as i16));
        u16x8::<Neon>::simd_from(neon, vrshrq_n_u16::<4>(vaddq_u16(top, scaled))).to_array()
    }
}

#[inline(always)]
pub(super) fn sample_lanes<S: Simd, T: ReconSample>(simd: S, line: &[T], col: usize) -> u16x8<S> {
    use crate::intra_dc_math::IntraLaneSample;
    if let Some(words) = T::u16_slice(line).and_then(|row| row.get(col..)?.first_chunk()) {
        return u16::load8(simd, words);
    }
    if let Some(bytes) = T::u8_slice(line).and_then(|row| row.get(col..)?.first_chunk()) {
        return u8::load8(simd, bytes);
    }
    u16x8::splat(simd, 0)
}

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
        let right = vertical(top[1], bottom[1]);
        right.store_slice(&mut output[4..]);
        *carried = right.to_array();
        top = bottom;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use refinemv_window_centre_with as overlap;

    #[test]
    fn blended_rows_and_12x12_overlap_match_oracle() {
        fn check_blend<S: Simd, T: ReconSample>(simd: S, max: u16) {
            let mut st = 0x9e37_79b9;
            let mut rnd = || (crate::lcg_next(&mut st) % (u64::from(max) + 1)) as u16;
            let alt = core::array::from_fn(|i| max * u16::from(i % 2 == 0));
            let bots = [[0; 8], [max; 8], alt, core::array::from_fn(|_| rnd())];
            for vp in 0..16u16 {
                for top in [0, 15, max / 2, max - 1, max] {
                    for bot in bots {
                        let (a, b) = (u16x8::splat(simd, top), u16x8::load_array(simd, bot));
                        let expected = |v: u32| {
                            bot.map(|bv| {
                                ((u32::from(top) * (16 - v) + u32::from(bv) * v + 128) >> 8) as u16
                            })
                        };
                        let row = expected(u32::from(vp));
                        assert_eq!(bilinear_blend_rows::<_, T>(a, b, vp).to_array(), row);
                        let (lo, hi) = blend_word_rows(a.combine(b), b.combine(a), vp).split();
                        assert_eq!(lo.to_array(), row);
                        assert_eq!(hi.to_array(), expected(16 - u32::from(vp)));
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
        check_12x12(be, &wide);
        check_12x12(be, &narrow);
    }

    fn check_12x12<T: ReconSample>(be: SimdBackend, samples: &[T]) {
        let view = PlaneSlice::from_published_strided(samples, 48, 40, 40, 30).unwrap();
        let plane = SearchPlane::new(&view, [39, 39]);
        let at = |px: i32, py: i32, hp: i32, vp: i32| [(px - 4) * 16 + hp, (py - 4) * 16 + vp];
        let (mut out, mut carry) = ([0u16; 256], BilinearOverlapCarry::default());
        let flat = |window: &[u16]| -> Vec<u16> {
            (2..14)
                .flat_map(|row| window[row * 16 + 2..][..12].iter().copied())
                .collect()
        };
        let expected = |x: usize, y: usize, h: i32, v: i32| -> Vec<u16> {
            let row = |k: usize| {
                i32::from(samples[k].to_u16()) * (16 - h) + i32::from(samples[k + 1].to_u16()) * h
            };
            (0..144)
                .map(|i| (y - 2 + i / 12) * 48 + x - 2 + i % 12)
                .map(|j| ((row(j) * (16 - v) + row(j + 48) * v + 128) >> 8) as u16)
                .collect()
        };
        for (h, v) in (0..16).flat_map(|h| (0..16).map(move |v| (h, v))) {
            for x in [7, 15] {
                assert!(overlap(be, &plane, at(x, 8, h, v), &mut out, &mut carry));
                assert_eq!(
                    flat(&out),
                    expected(x as usize, 8, h, v),
                    "x={x} h={h} v={v}"
                );
            }
        }
        assert!(overlap(be, &plane, at(7, 8, 5, 9), &mut out, &mut carry));
        for (place, len) in [
            (at(1, 8, 5, 9), 256),
            (at(30, 8, 5, 9), 256),
            (at(15, 20, 5, 9), 256),
            (at(15, 8, 5, 9), 221),
        ] {
            assert!(!overlap(be, &plane, place, &mut out[..len], &mut carry));
        }
        let other = PlaneSlice::from_strided(samples, 44, 40, 40).unwrap();
        let other = SearchPlane::new(&other, [39, 39]);
        assert!(overlap(be, &other, at(7, 2, 5, 9), &mut out, &mut carry));
        assert!(overlap(be, &plane, at(15, 2, 5, 9), &mut out, &mut carry));
        assert_eq!(flat(&out), expected(15, 2, 5, 9));
        for poison in [false, true] {
            let mut cur = BilinearOverlapCarry::default();
            assert!(overlap(be, &plane, at(7, 8, 5, 9), &mut out, &mut cur));
            if poison {
                cur.columns = [[u16::MAX; 8]; 12];
            }
            assert!(overlap(be, &plane, at(15, 8, 5, 9), &mut out, &mut cur));
            assert_eq!(flat(&out) == expected(15, 8, 5, 9), !poison);
        }
        carry.columns = [[u16::MAX; 8]; 12];
        for (x, y, h, v) in [(15, 9, 5, 9), (11, 8, 5, 9), (15, 8, 6, 9)] {
            assert!(overlap(be, &plane, at(x, y, h, v), &mut out, &mut carry));
            assert_eq!(flat(&out), expected(x as usize, y as usize, h, v));
        }
    }

    #[test]
    fn stride_change_and_overflow_reject_carry_reuse() {
        fn check<T: ReconSample>(be: SimdBackend, samples: &[T; 468]) {
            let view1 = PlaneSlice::from_strided(samples, 32, 21, 13).unwrap();
            let view2 = PlaneSlice::from_strided(samples, 36, 21, 13).unwrap();
            let p1 = SearchPlane::new(&view1, [20, 12]);
            let p2 = SearchPlane::new(&view2, [20, 12]);
            for (first, second) in [([-32, -32], [96, -32]), ([-27, -23], [101, -23])] {
                let (mut reused, mut fresh) = ([0u16; 256], [0u16; 256]);
                let mut carry = BilinearOverlapCarry::default();
                assert!(overlap(be, &p1, first, &mut reused, &mut carry));
                assert!(overlap(be, &p2, second, &mut reused, &mut carry));
                assert!(overlap(
                    be,
                    &p2,
                    second,
                    &mut fresh,
                    &mut BilinearOverlapCarry::default()
                ));
                assert_eq!(reused, fresh);
            }
            let huge = PlaneSlice::from_parts(
                samples,
                usize::MAX,
                crate::PlaneSize::new_unchecked(21, 13),
                crate::PlaneRect::new_unchecked(0, 0, 21, 13),
            );
            let mut unchanged = [0u16; 256];
            assert!(!overlap(
                be,
                &SearchPlane::new(&huge, [20, 12]),
                [96, -32],
                &mut unchanged,
                &mut BilinearOverlapCarry::default(),
            ));
        }
        let bytes: [u8; 468] = core::array::from_fn(|i| (i % 251) as u8);
        let words = bytes.map(|b| u16::from(b) << 2);
        for be in crate::wide_kernels::test_support::host_backends() {
            check(be, &bytes);
            check(be, &words);
        }
    }
}

#[cfg(test)]
#[path = "tip_overlap/registered.rs"]
mod registered;
