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
    use crate::KernelSelection;

    fn test_kernels() -> Option<KernelSelection> {
        let resolved =
            splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto).ok()?;
        let ks = KernelSelection::of(resolved);
        #[cfg(target_arch = "x86_64")]
        if std::env::var_os("SPLOT_REQUIRE_AVX512").is_some() {
            assert!(
                ks.avx512_v4().is_some(),
                "SPLOT_REQUIRE_AVX512 set without Avx512V4"
            );
        }
        Some(ks)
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
        let Some(ks) = test_kernels() else {
            return;
        };
        let expect_v4 = ks.has_avx512_v4();
        let mut seed = 0x51a7_c0de_1234_9999u64;

        for &(w, h) in &[(16, 4), (16, 7), (16, 16), (32, 8), (32, 32), (64, 16)] {
            let stride = w + 5;
            let src: Vec<u16> = (0..h * stride)
                .map(|_| (crate::lcg_next(&mut seed) % 1024) as u16)
                .collect();
            let pred: Vec<u16> = (0..h * stride)
                .map(|_| (crate::lcg_next(&mut seed) % 1024) as u16)
                .collect();
            let got_sad = distortion::sad_u16_v4(ks, &src, stride, &pred, stride, w, h);
            assert_eq!(got_sad.is_some(), expect_v4, "sad {w}x{h}");
            if let Some(got_sad) = got_sad {
                let mut exp = 0u32;
                for y in 0..h {
                    for x in 0..w {
                        exp += u32::from(src[y * stride + x].abs_diff(pred[y * stride + x]));
                    }
                }
                assert_eq!(got_sad, exp, "sad {w}x{h}");
            }
            if w >= 32 {
                let mut res = vec![0i32; w * h];
                let ran =
                    distortion::residual_u16_v4(ks, &src, stride, &pred, stride, (w, h), &mut res);
                assert_eq!(ran, expect_v4, "residual {w}x{h}");
                if ran {
                    for y in 0..h {
                        for x in 0..w {
                            assert_eq!(
                                res[y * w + x],
                                i32::from(src[y * stride + x]) - i32::from(pred[y * stride + x])
                            );
                        }
                    }
                }
                if h.is_multiple_of(8) {
                    let got_satd =
                        distortion::satd_8x8_block_v4(ks, &src, stride, &pred, stride, w, h);
                    assert_eq!(got_satd.is_some(), expect_v4, "satd {w}x{h}");
                    if let Some(got_satd) = got_satd {
                        assert_eq!(
                            got_satd,
                            hadamard8_scalar(&src, stride, &pred, stride, w, h),
                            "satd {w}x{h}"
                        );
                    }
                }
            }
        }

        let hi_src = vec![65535u16; 32 * 8];
        let hi_pred = vec![0u16; 32 * 8];
        let got_hi_sad = distortion::sad_u16_v4(ks, &hi_src, 32, &hi_pred, 32, 32, 8);
        assert_eq!(got_hi_sad.is_some(), expect_v4);
        if let Some(sad) = got_hi_sad {
            assert_eq!(sad, 65535 * 32 * 8);
        }
        assert!(distortion::satd_8x8_block_v4(ks, &hi_src, 32, &hi_pred, 32, 32, 8).is_none());

        for &(h, count) in &[(4usize, 16usize), (8, 23), (8, 32), (16, 47)] {
            let ss = 7;
            let ps = count + 6;
            let src: Vec<u16> = (0..h * ss)
                .map(|_| (crate::lcg_next(&mut seed) % 1024) as u16)
                .collect();
            let pred: Vec<u16> = (0..h * ps)
                .map(|_| (crate::lcg_next(&mut seed) % 1024) as u16)
                .collect();
            let mut out = vec![0u32; count];
            let ran = distortion::sad_row_candidates_v4(ks, &src, ss, &pred, ps, h, &mut out);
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
        let Some(ks) = test_kernels() else {
            return;
        };
        let expect_v4 = ks.has_avx512_v4();
        let mut seed = 0x2468_ace0_1357_9bdfu64;

        for &(w, h) in &[(16usize, 4usize), (16, 16), (32, 16), (32, 32), (64, 16)] {
            let ss = w + 5;
            let ps = w + 7;
            let src: Vec<u16> = (0..h * ss)
                .map(|_| (crate::lcg_next(&mut seed) % 1024) as u16)
                .collect();
            let pred: Vec<u16> = (0..(h + 2) * ps)
                .map(|_| (crate::lcg_next(&mut seed) % 1024) as u16)
                .collect();
            for &frac in &[(4u32, 0u32), (0, 4), (4, 4)] {
                let mut dst = vec![0u16; w * h];
                let ran = motion::fast_bilinear_predict_v4(ks, &pred, ps, &mut dst, (w, h), frac);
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
                            ks,
                            (&src, ss),
                            (&pred, ps),
                            (w, h),
                            frac,
                            step,
                        );
                        assert_eq!(got.is_some(), expect_v4, "fb_sad {w}x{h} {frac:?} s={step}");
                        if let Some(got) = got {
                            let mut exp = 0u64;
                            let mut y = 0;
                            while y < h {
                                for x in 0..w {
                                    let p00 = u32::from(pred[y * ps + x]);
                                    let interp = match frac {
                                        (4, 0) => (p00 + u32::from(pred[y * ps + x + 1]) + 1) >> 1,
                                        (0, 4) => {
                                            (p00 + u32::from(pred[(y + 1) * ps + x]) + 1) >> 1
                                        }
                                        _ => {
                                            (p00 + u32::from(pred[y * ps + x + 1])
                                                + u32::from(pred[(y + 1) * ps + x])
                                                + u32::from(pred[(y + 1) * ps + x + 1])
                                                + 2)
                                                >> 2
                                        }
                                    };
                                    exp += u64::from(u32::from(src[y * ss + x]).abs_diff(interp));
                                }
                                y += step;
                            }
                            assert_eq!(got, exp * step as u64, "fb_sad {w}x{h} {frac:?} s={step}");
                        }
                    }
                }
            }
        }

        for &(cols, rows) in &[(2usize, 1usize), (3, 2), (4, 2), (5, 2), (6, 2), (9, 2)] {
            let ss = cols * 8 + 5;
            let rs = cols * 8 + 7;
            let src: Vec<u8> = (0..rows * 8 * ss)
                .map(|_| crate::lcg_next(&mut seed) as u8)
                .collect();
            let refs: Vec<u8> = (0..rows * 8 * rs)
                .map(|_| crate::lcg_next(&mut seed) as u8)
                .collect();
            let mut out = vec![[0u32; 4]; cols * rows];
            let ran = motion::sad8x8_x4_v4(ks, &src, ss, &refs, rs, cols, &mut out);
            assert_eq!(ran, expect_v4 && cols >= 4, "sad8x8_x4 {cols}x{rows}");
            if ran {
                for y in 0..rows {
                    for x in 0..cols {
                        for lane in 0..4 {
                            let mut exp = 0u32;
                            for dy in 0..8 {
                                for dx in 0..8 {
                                    let s = src[(y * 8 + dy) * ss + x * 8 + dx];
                                    let r = refs[(y * 8 + dy) * rs + x * 8 + dx + lane];
                                    exp += u32::from(s.abs_diff(r));
                                }
                            }
                            assert_eq!(out[y * cols + x][lane], exp, "sad8x8_x4 {cols}x{rows}");
                        }
                    }
                }
            }
        }

        for &len in &[256usize, 289, 480, 513] {
            let mut row = |extra| {
                let mut pixels = vec![0; 2 * len + extra];
                pixels[32..64].fill(255);
                pixels[64..128].iter_mut().step_by(2).for_each(|p| *p = 255);
                pixels[128..].fill_with(|| crate::lcg_next(&mut seed) as u8);
                pixels
            };
            let (top, bot) = (row(3), row(5));
            let mut out = vec![0u8; len];
            let ran = motion::downscale_row_v4(ks, &top, &bot, &mut out);
            assert_eq!(ran, expect_v4, "downscale len={len}");
            if ran {
                for i in 0..len {
                    let pair = |r: &[u8]| u16::from(r[2 * i]) + u16::from(r[2 * i + 1]);
                    let exp = ((pair(&top) + pair(&bot) + 2) / 4) as u8;
                    assert_eq!(out[i], exp, "downscale len={len} i={i}");
                }
            }
        }
    }

    #[test]
    fn encode_v4_misc_kernels_match_scalar() {
        let Some(ks) = test_kernels() else {
            return;
        };
        let expect_v4 = ks.has_avx512_v4();
        let mut seed = 0xfeed_face_cafe_0123u64;

        for &(out_h, ph) in &[(16usize, false), (32, false), (16, true), (32, true)] {
            let in_h = if ph { 2 * out_h } else { out_h };
            let residual: Vec<i32> = (0..64 * in_h)
                .map(|_| ((crate::lcg_next(&mut seed) % 4096) as i32) - 2048)
                .collect();
            let mut out = vec![0i32; 32 * out_h];
            let ran = misc::pair_sum_v4(ks, 64, (32, out_h), (true, ph), &residual, &mut out);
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
            let p0: Vec<u16> = (0..len)
                .map(|_| (crate::lcg_next(&mut seed) % 1024) as u16)
                .collect();
            let p1: Vec<u16> = (0..len)
                .map(|_| (crate::lcg_next(&mut seed) % 1024) as u16)
                .collect();
            let c: Vec<u16> = (0..len)
                .map(|_| (crate::lcg_next(&mut seed) % 1024) as u16)
                .collect();
            for &shift in &[0u32, 2, 4, 16] {
                let mut dm = vec![0u8; len];
                let ran_dm = misc::compound_diff_mask_v4(ks, &p0, &p1, shift, &mut dm);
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
            let mut pf = vec![0i32; len];
            let ran_pf = misc::pair_features_v4(ks, &p0, &p1, &c, &mut pf);
            assert_eq!(ran_pf, expect_v4, "pair_features len={len}");
            if ran_pf {
                for i in 0..len {
                    assert_eq!(
                        pf[i],
                        i32::from(p0[i]) + i32::from(p1[i]) - 2 * i32::from(c[i])
                    );
                }
            }
        }

        for &len in &[64usize, 73, 537] {
            let a: Vec<u16> = (0..len)
                .map(|_| (crate::lcg_next(&mut seed) % 1024) as u16)
                .collect();
            let b: Vec<u16> = (0..len)
                .map(|_| (crate::lcg_next(&mut seed) % 1024) as u16)
                .collect();
            let mut df = vec![0i32; len];
            let ran_df = misc::differences_v4(ks, &a, &b, &mut df);
            assert_eq!(ran_df, expect_v4, "differences len={len}");
            if ran_df {
                for i in 0..len {
                    assert_eq!(df[i], i32::from(a[i]) - i32::from(b[i]));
                }
            }
        }

        for mc in 1..=7 {
            let mids: Vec<u16> = (1..=mc).map(|k| (k * 120) as u16).collect();
            for &len in &[64usize, 79, 256] {
                let mut samples: Vec<u16> = (0..len)
                    .map(|_| (crate::lcg_next(&mut seed) % 1024) as u16)
                    .collect();
                for (j, &m) in mids.iter().enumerate() {
                    if j * 3 + 2 < len {
                        samples[j * 3] = m.saturating_sub(1);
                        samples[j * 3 + 1] = m;
                        samples[j * 3 + 2] = m + 1;
                    }
                }
                let mut out = vec![0u8; len];
                let ran = misc::colours_nearest_sorted_v4(ks, &samples, &mids, &mut out);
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
