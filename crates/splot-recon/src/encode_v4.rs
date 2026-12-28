// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Safe pure-L1 `x86-64-v4` AVX-512 encoder kernels hosted in `splot-recon` so `splot-encode`
//! remains `#![forbid(unsafe_code)]` with zero Skylake-SP L2 downclocking (`zmul = 0`).

pub mod distortion;
pub mod misc;
pub mod motion;

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn reduce_add_u32x16(v: core::arch::x86_64::__m512i) -> u64 {
    use core::arch::x86_64::*;
    let lo = _mm512_cvtepu32_epi64(_mm512_castsi512_si256(v));
    let hi = _mm512_cvtepu32_epi64(_mm512_extracti64x4_epi64::<1>(v));
    let sum = _mm512_add_epi64(lo, hi);
    let s256 = _mm256_add_epi64(
        _mm512_castsi512_si256(sum),
        _mm512_extracti64x4_epi64::<1>(sum),
    );
    let s128 = _mm_add_epi64(
        _mm256_castsi256_si128(s256),
        _mm256_extracti128_si256::<1>(s256),
    );
    let hi64 = _mm_unpackhi_epi64(s128, s128);
    _mm_cvtsi128_si64(_mm_add_epi64(s128, hi64)) as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wide_kernels::test_support::host_backends;
    use splot_core::simd::SelectedBackend;

    fn samples<T: crate::ReconSample>(seed: &mut u64, len: usize, invert: bool) -> Vec<T> {
        let max = T::MAX_VALUE.min(1023);
        (0..len)
            .map(|i| {
                let v = match i % 64 {
                    0..=17 => [0, max][(i & 1) ^ usize::from(invert)],
                    32..=47 => max * u16::from(invert),
                    _ => crate::lcg_next(seed) as u16 & max,
                };
                T::try_from_u16(v).unwrap()
            })
            .collect()
    }

    fn hadamard8_scalar(
        src: &[u16],
        ss: usize,
        pred: &[u16],
        ps: usize,
        width: usize,
        height: usize,
    ) -> u64 {
        let mut total = 0u64;
        for by in (0..height).step_by(8) {
            for bx in (0..width).step_by(8) {
                let mut mat = [[0i32; 8]; 8];
                for dy in 0..8 {
                    for dx in 0..8 {
                        mat[dy][dx] = i32::from(src[(by + dy) * ss + bx + dx])
                            - i32::from(pred[(by + dy) * ps + bx + dx]);
                    }
                }
                let fwht8 = |lane: &mut [i32; 8]| {
                    for step in [1usize, 2, 4] {
                        for base in (0..8).step_by(step * 2) {
                            for idx in 0..step {
                                let (lo, hi) = (lane[base + idx], lane[base + idx + step]);
                                lane[base + idx] = lo + hi;
                                lane[base + idx + step] = lo - hi;
                            }
                        }
                    }
                };
                for row in &mut mat {
                    fwht8(row);
                }
                for col_idx in 0..8 {
                    let mut col = core::array::from_fn(|row_idx| mat[row_idx][col_idx]);
                    fwht8(&mut col);
                    for coeff in col {
                        total += coeff.unsigned_abs() as u64;
                    }
                }
            }
        }
        total
    }

    #[test]
    fn encode_v4_distortion_kernels_match_scalar() {
        let be = host_backends().last();
        let expect_v4 = be.is_some_and(|be| be.kind() == SelectedBackend::Avx512);
        let mut seed = 0x51a7_c0de_1234_9999u64;

        for &(w, h) in &[(32usize, 8usize), (32, 32), (64, 16)] {
            let stride = w + 5;
            let src: Vec<u16> = samples(&mut seed, h * stride, false);
            let pred: Vec<u16> = samples(&mut seed, h * stride, true);
            if expect_v4 {
                for _ in 0..h {
                    let src8: Vec<u8> = samples(&mut seed, h * stride, false);
                    let pred8: Vec<u8> = samples(&mut seed, h * stride, true);
                    let wide = |s: &[u8]| s.iter().copied().map(u16::from).collect::<Vec<_>>();
                    let got_satd =
                        distortion::satd_8x8_block_v4(be, &src8, stride, &pred8, stride, w, h);
                    assert_eq!(got_satd.is_some(), expect_v4, "satd u8 {w}x{h}");
                    if let Some(got_satd) = got_satd {
                        let (src, pred) = (wide(&src8), wide(&pred8));
                        let exp = hadamard8_scalar(&src, stride, &pred, stride, w, h);
                        assert_eq!(got_satd, exp, "satd u8 {w}x{h}");
                    }
                }
            }
            let end = (h - 1) * stride + w;
            let block = |a: &[u16], b: &[u16]| {
                distortion::satd_8x8_block_v4(be, a, stride, b, stride, w, h)
            };
            let got_satd = block(&src[..end], &pred[..end]);
            assert!(block(&src[..end - 1], &pred).is_none());
            assert!(block(&src, &pred[..end - 1]).is_none());
            assert!(
                distortion::satd_8x8_block_v4(be, &src, usize::MAX, &pred, stride, w, h).is_none()
            );
            assert_eq!(got_satd.is_some(), expect_v4, "satd {w}x{h}");
            if let Some(got_satd) = got_satd {
                assert_eq!(
                    got_satd,
                    hadamard8_scalar(&src, stride, &pred, stride, w, h),
                    "satd {w}x{h}"
                );
            }
        }

        let mut hi_sad = [0; 16];
        let ran = distortion::sad_row_candidates_v4(
            be,
            &[u16::MAX; 4 * 8],
            4,
            &[0; 19 * 8],
            19,
            8,
            &mut hi_sad,
        );
        assert_eq!(ran, expect_v4);
        if ran {
            assert_eq!(hi_sad, [65535 * 4 * 8; 16]);
        }

        for &(h, count) in &[(4usize, 16usize), (8, 23), (8, 32), (16, 47)] {
            let ss = 7;
            let ps = count + 6;
            let src: Vec<u16> = samples(&mut seed, h * ss, false);
            let pred: Vec<u16> = samples(&mut seed, h * ps, true);
            let mut out = vec![0u32; count];
            let ran = distortion::sad_row_candidates_v4(be, &src, ss, &pred, ps, h, &mut out);
            assert_eq!(ran, expect_v4, "sad_row_candidates {h}x{count}");
            if ran {
                for k in 0..count {
                    let mut exp = 0u32;
                    for y in 0..h {
                        for c in 0..4 {
                            exp += u32::from(src[y * ss + c].abs_diff(pred[y * ps + k + c]));
                        }
                    }
                    assert_eq!(out[k], exp, "sad_row_candidates k={k}");
                }
            }
        }
    }

    #[test]
    fn encode_v4_motion_kernels_match_scalar() {
        let be = host_backends().last();
        let expect_v4 = be.is_some_and(|be| be.kind() == SelectedBackend::Avx512);
        let mut seed = 0x2468_ace0_1357_9bdfu64;

        for &(w, h) in &[
            (16usize, 4usize),
            (16, 16),
            (32, 16),
            (32, 32),
            (64, 16),
            (64, 63),
        ] {
            let ss = w + 5;
            let ps = w + 7;
            let src: Vec<u16> = samples(&mut seed, h * ss, false);
            let pred: Vec<u16> = samples(&mut seed, (h + 2) * ps, true);
            for &frac in &[(4u32, 0u32), (0, 4), (4, 4)] {
                let mut dst = vec![0u16; w * h];
                let ran = motion::fast_bilinear_predict_v4(be, &pred, ps, &mut dst, (w, h), frac);
                assert_eq!(ran, expect_v4, "fb_predict {w}x{h} {frac:?}");
                if ran {
                    for y in 0..h {
                        for x in 0..w {
                            let p00 = u32::from(pred[y * ps + x]);
                            let exp = match frac {
                                (4, 0) => (p00 + u32::from(pred[y * ps + x + 1]) + 1) >> 1,
                                (0, 4) => (p00 + u32::from(pred[(y + 1) * ps + x]) + 1) >> 1,
                                _ => {
                                    (p00 + u32::from(pred[y * ps + x + 1])
                                        + u32::from(pred[(y + 1) * ps + x])
                                        + u32::from(pred[(y + 1) * ps + x + 1])
                                        + 2)
                                        >> 2
                                }
                            } as u16;
                            assert_eq!(
                                dst[y * w + x],
                                exp,
                                "fb_predict {w}x{h} {frac:?} ({x},{y})"
                            );
                        }
                    }
                }
                if w >= 32 {
                    for &step in &[1usize, 2] {
                        let got = motion::fast_bilinear_sad_v4(
                            be,
                            (&src, ss),
                            (&pred, ps),
                            (w, h),
                            frac,
                            step,
                        );
                        assert_eq!(
                            got.is_some(),
                            expect_v4 && frac == (0, 4) && step == 1,
                            "fb_sad {w}x{h} {frac:?} s={step}"
                        );
                        if let Some(got) = got {
                            let mut exp = 0u64;
                            for y in 0..h {
                                for x in 0..w {
                                    let i = y * ps + x;
                                    let value = (pred[i] + pred[i + ps] + 1) >> 1;
                                    exp += u64::from(src[y * ss + x].abs_diff(value));
                                }
                            }
                            assert_eq!(got, exp, "vertical SAD {w}x{h}");
                        }
                    }
                }
            }
        }

        for (cols, rows) in [(2, 1), (3, 2), (4, 2), (5, 2), (6, 2), (8, 8), (9, 2)] {
            let ss = cols * 8 + 5;
            let rs = cols * 8 + 7;
            let src: Vec<u8> = samples(&mut seed, rows * 8 * ss, false);
            let refs: Vec<u8> = samples(&mut seed, rows * 8 * rs, true);
            let sad = |a: usize, b: usize, w: usize, h: usize| {
                (0..h * w)
                    .map(|i| {
                        u32::from(
                            src[a + i / w * ss + i % w].abs_diff(refs[b + i / w * rs + i % w]),
                        )
                    })
                    .sum::<u32>()
            };
            let mut out = vec![[0u32; 4]; cols * rows];
            let ran = motion::sad8x8_x4_v4(be, &src, ss, &refs, rs, cols, &mut out);
            assert_eq!(ran, expect_v4 && cols >= 4, "sad8x8_x4 {cols}x{rows}");
            if ran {
                for (i, costs) in out.into_iter().enumerate() {
                    let at = |stride| 8 * ((i / cols) * stride + i % cols);
                    assert_eq!(
                        costs,
                        core::array::from_fn(|k| sad(at(ss), at(rs) + k, 8, 8))
                    );
                }
            }
            #[cfg(target_arch = "x86_64")]
            if let Some(v4) = be.and_then(splot_core::simd::SimdBackend::avx512_v4) {
                for n in 3..=5 {
                    let mut costs = [u32::MAX; 7];
                    let run = |len, dst: &mut [u32]| {
                        motion::sad_offsets_v4(
                            v4,
                            (&src[..3 * ss + 4], ss),
                            (&refs[..len], rs),
                            (4, 4),
                            dst,
                        )
                    };
                    assert!(!run(3 * rs + 7, &mut costs[1..=n]));
                    assert_eq!(costs, [u32::MAX; 7]);
                    assert!(run(3 * rs + 8, &mut costs[1..=n]));
                    assert!(
                        costs[1..=n]
                            .iter()
                            .copied()
                            .eq((0..n).map(|x| sad(0, x, 4, 4)))
                    );
                    assert_eq!((costs[0], costs[n + 1]), (u32::MAX, u32::MAX));
                }
                let tail = 8 * cols - usize::from(rows > 1);
                let end = 7 * rs + tail;
                for w in [4, 8] {
                    let n = tail + 1 - w;
                    let mut costs = vec![u32::MAX; n];
                    let src = (&src[..7 * ss + w], ss);
                    let run = |len, dst: &mut [u32]| {
                        motion::sad_offsets_v4(v4, src, (&refs[..len], rs), (w, 8), dst)
                    };
                    assert!(!run(end - 1, &mut costs));
                    assert!(!run(end, &mut costs[..16 - w]));
                    assert!(costs.iter().all(|&x| x == u32::MAX));
                    assert!(run(end, &mut costs));
                    assert!(costs.into_iter().eq((0..n).map(|x| sad(0, x, w, 8))));
                }
            }
        }
    }

    #[test]
    fn encode_v4_misc_kernels_match_scalar() {
        let be = host_backends().last();
        let expect_v4 = be.is_some_and(|be| be.kind() == SelectedBackend::Avx512);
        let mut seed = 0xfeed_face_cafe_0123u64;

        for &(out_h, ph) in &[(16usize, false), (32, false), (16, true), (32, true)] {
            let in_h = if ph { 2 * out_h } else { out_h };
            let residual: Vec<i32> = (0..64 * in_h)
                .map(|i| match i % 64 {
                    0..=17 => [-2048, 2047][i & 1],
                    18..=33 => 0,
                    _ => ((crate::lcg_next(&mut seed) % 4096) as i32) - 2048,
                })
                .collect();
            let mut out = vec![0i32; 32 * out_h];
            let ran = misc::pair_sum_v4(be, 64, (32, out_h), (true, ph), &residual, &mut out);
            assert_eq!(ran, expect_v4, "pair_sum h={out_h} ph={ph}");
            if ran {
                for y in 0..out_h {
                    for x in 0..32 {
                        let exp = if ph {
                            residual[2 * y * 64 + 2 * x]
                                + residual[2 * y * 64 + 2 * x + 1]
                                + residual[(2 * y + 1) * 64 + 2 * x]
                                + residual[(2 * y + 1) * 64 + 2 * x + 1]
                        } else {
                            residual[y * 64 + 2 * x] + residual[y * 64 + 2 * x + 1]
                        };
                        assert_eq!(out[y * 32 + x], exp, "pair_sum h={out_h} ph={ph} ({x},{y})");
                    }
                }
            }
        }

        for &len in &[128usize, 141, 537] {
            let p0: Vec<u16> = samples(&mut seed, len, false);
            let p1: Vec<u16> = samples(&mut seed, len, true);
            for &shift in &[0u32, 2, 4, 16] {
                let mut dm = vec![0u8; len];
                let ran_dm = misc::compound_diff_mask_v4(be, &p0, &p1, shift, &mut dm);
                assert_eq!(ran_dm, expect_v4, "diff_mask len={len} shift={shift}");
                if ran_dm {
                    let eff = shift.saturating_add(4);
                    for i in 0..len {
                        let shifted = if eff >= 16 {
                            0
                        } else {
                            p0[i].abs_diff(p1[i]) >> eff
                        };
                        let exp = (38 + shifted).min(64) as u8;
                        assert_eq!(dm[i], exp);
                    }
                }
            }
        }

        for mc in 1..=7 {
            let mids: Vec<u16> = (1..=mc).map(|k| (k * 120) as u16).collect();
            for &len in &[64usize, 79, 256] {
                let mut samples: Vec<u16> = samples(&mut seed, len, false);
                for (j, &m) in mids.iter().enumerate() {
                    if j * 3 + 2 < len {
                        samples[j * 3] = m.saturating_sub(1);
                        samples[j * 3 + 1] = m;
                        samples[j * 3 + 2] = m + 1;
                    }
                }
                let mut out = vec![0u8; len];
                let ran = misc::colours_nearest_sorted_v4(be, &samples, &mids, &mut out);
                assert_eq!(ran, expect_v4, "colours len={len} mc={mc}");
                if ran {
                    for i in 0..len {
                        let exp = mids.iter().filter(|&&m| samples[i] > m).count() as u8;
                        assert_eq!(out[i], exp, "colours len={len} mc={mc} i={i}");
                    }
                }
            }
        }
    }
}
