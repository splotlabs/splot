// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::wide_kernels::WideKernels;
use crate::wide_kernels::test_support::native_avx512;
use std::hint::black_box;

/// The first `count` of 32 coefficients set from `seed`, inside `i16` or, for
/// `wide`, up to the clamp bound of 10-bit input; every fourth one at a limit.
fn coefs(count: usize, wide: bool, seed: u32) -> [i32; IST_8X8_HEIGHT] {
    let (low, high) = if wide {
        (-(1 << 17), (1 << 17) - 1)
    } else {
        (-32768, 32767)
    };
    let mut state = seed;
    core::array::from_fn(|i| {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        match (i < count, i % 4) {
            (false, _) => 0,
            (true, 0) if state & 1 == 0 => low,
            (true, 0) => high,
            (true, _) => low + (state >> 8) as i32 % (high - low + 1),
        }
    })
}

fn narrow_sums<S: Simd>(
    simd: S,
    pairs: &[[i16; 2 * IST_8X8_WIDTH]],
    coefs: &[i32],
    wide: bool,
) -> [i32; IST_8X8_WIDTH] {
    let mut sums = [i32x8::splat(simd, 0); IST_8X8_WIDTH / 8];
    accumulate_kernel_pairs(simd, pairs, coefs, wide, &mut sums);
    let mut out = [0i32; IST_8X8_WIDTH];
    for (sum, out) in sums.iter().zip(out.as_chunks_mut::<8>().0) {
        sum.store_array(out);
    }
    out
}

/// The 32-lane sums equal the 8-lane sums for 16-bit and wide coefficients
/// and any coefficient count, in every kernel; full fused `ist_8x8_v4` and
/// `ist_4x4_v4` match scalar reference across all raster layouts, transposes,
/// bit depths, and block strides.
#[test]
fn wide_secondary_sums_match_the_8_lane_sums() {
    let Some(v4) = native_avx512() else {
        return;
    };
    let sums = WideKernels::of(v4).ist_8x8_sums;
    for kernel in IST_8X8_PACKED.iter().flatten().flatten() {
        for wide in [false, true] {
            for (count, seed) in [2, 8, 12, 16, 20, 24, 32].into_iter().zip(1..) {
                let coefs = coefs(count, wide, seed);
                let narrow = baseline_simd!(simd => narrow_sums(simd, &kernel.pairs, &coefs, wide));
                assert_eq!(
                    sums(&kernel.pairs, &coefs, wide),
                    narrow,
                    "native wide {wide} count {count}"
                );
            }
        }
    }
    let resolved = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Avx512).unwrap();
    let (be, ks) = (resolved.backend(), KernelSelection::of(resolved));
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        let wide_input = bit_depth == BitDepth::Ten;
        for transpose in [false, true] {
            for w in [8usize, 16, 32] {
                for kernel in 0..IST_SET_SIZE_8X8 {
                    for sec_tx_type in 1..STX_TYPES {
                        let params = SecondaryInverseTransform {
                            w,
                            h: 8,
                            n: IST_8X8_HEIGHT,
                            kernel,
                            sec_tx_type,
                            primary_scan_class: TransformClass::TwoD,
                            transpose,
                            bit_depth,
                        };
                        let c = coefs(
                            IST_8X8_HEIGHT,
                            wide_input,
                            (kernel * 7 + sec_tx_type) as u32,
                        );
                        let mut got = vec![0i32; w * 8];
                        let mut exp = vec![0i32; w * 8];
                        transform_into_with(be, ks, &c, &params, w, &mut got, 0);
                        reference::inverse(&params, &c, &mut exp);
                        assert_eq!(
                            got, exp,
                            "ist_8x8_v4 {bit_depth:?} w={w} k={kernel} s={sec_tx_type} tr={transpose}"
                        );
                    }
                }
            }
            for (w, h) in [(4usize, 4usize), (8, 4), (4, 8), (16, 4), (32, 4)] {
                for kernel in [0, 6, 13] {
                    for sec_tx_type in 1..STX_TYPES {
                        let params = SecondaryInverseTransform {
                            w,
                            h,
                            n: IST_4X4_HEIGHT,
                            kernel,
                            sec_tx_type,
                            primary_scan_class: TransformClass::TwoD,
                            transpose,
                            bit_depth,
                        };
                        let c = coefs(
                            IST_4X4_HEIGHT,
                            wide_input,
                            (kernel * 5 + sec_tx_type) as u32,
                        );
                        let mut got = vec![0i32; w * h];
                        let mut exp = vec![0i32; w * h];
                        transform_into_with(be, ks, &c, &params, w, &mut got, 0);
                        reference::inverse(&params, &c[..IST_4X4_HEIGHT], &mut exp);
                        assert_eq!(
                            got, exp,
                            "ist_4x4_v4 {bit_depth:?} {w}x{h} k={kernel} s={sec_tx_type} tr={transpose}"
                        );
                    }
                }
            }
        }
    }
}

impl crate::wide_kernels::catalog::RegisteredFixture for crate::wide_kernels::IstSumsFn {
    fn cases(row: &crate::wide_kernels::catalog::Row, entry: Option<Self>) {
        let pairs = &IST_8X8_PACKED[0][0][0].pairs;
        for wide in [false, true] {
            for count in [2, 8, 16, 24, 32] {
                let coefs = coefs(count, wide, 1);
                let input = crate::kernel_timing::fingerprint(
                    pairs
                        .iter()
                        .flatten()
                        .flat_map(|v| v.to_le_bytes())
                        .chain(coefs.iter().flat_map(|v| v.to_le_bytes())),
                );
                let expected: [i32; IST_8X8_WIDTH] = core::array::from_fn(|column| {
                    pairs
                        .iter()
                        .zip(coefs.chunks_exact(2))
                        .map(|(pair, c)| {
                            i32::from(pair[2 * column]) * c[0]
                                + i32::from(pair[2 * column + 1]) * c[1]
                        })
                        .sum()
                });
                let shape = if wide { "wide" } else { "i16" };
                let layout = format!(
                    r#""sample_type":"i32","shape":[32,48],"wide_coefficients":{wide},"outputs_per_call":48"#
                );
                let prefix_shape;
                let shape = if count == 32 {
                    shape
                } else {
                    prefix_shape = format!("{shape}/prefix-{count}");
                    &prefix_shape
                };
                let arguments = || black_box((pairs, &coefs[..], wide));
                splot_core::with_simd!(row.backend(), simd => row.compare(
                    (shape, &layout), input, (),
                    |()| {
                        let (pairs, coefs, wide) = arguments();
                        narrow_sums(simd, pairs, coefs, wide)
                    },
                    entry.map(|call| move |(): &mut ()| {
                        let (pairs, coefs, wide) = arguments();
                        call(pairs, coefs, wide)
                    }),
                    |(), sums| assert_eq!(sums, expected),
                ));
            }
        }
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_wide_ist_full() {
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let (be, ks) = (resolved.backend(), KernelSelection::of(resolved));
    let wide_enabled = ks != KernelSelection::default();
    let row = crate::wide_kernels::catalog::Row {
        selection: (policy, resolved),
        field: "ist_full",
    };
    for (name, w, h, n, kernel, transpose, bd) in [
        ("8x8_i16_taper", 8, 8, 32, 0, false, BitDepth::Eight),
        ("8x8_wide_taper", 8, 8, 32, 0, false, BitDepth::Ten),
        ("8x8_i16_6col", 8, 8, 32, 5, true, BitDepth::Eight),
        ("8x8_i16_6row", 8, 8, 32, 5, false, BitDepth::Eight),
        ("4x4_i16", 4, 4, 8, 0, false, BitDepth::Eight),
        ("4x4_wide", 4, 4, 8, 0, false, BitDepth::Ten),
        ("4x4_wide_tr", 4, 4, 8, 0, true, BitDepth::Ten),
    ] {
        let params = SecondaryInverseTransform {
            w,
            h,
            n,
            kernel,
            sec_tx_type: 1,
            primary_scan_class: TransformClass::TwoD,
            transpose,
            bit_depth: bd,
        };
        let c = coefs(n, bd == BitDepth::Ten, 1);
        let mut expected = vec![0i32; w * h];
        reference::inverse(&params, &c[..n], &mut expected);
        let input = crate::kernel_timing::fingerprint(c[..n].iter().flat_map(|v| v.to_le_bytes()));
        let layout = format!(
            r#""sample_type":"i32","shape":[{w},{h}],"bit_depth":{},"transpose":{transpose},"outputs_per_call":{}"#,
            bd.bits(),
            w * h
        );
        let args = || black_box((&c, &params));
        row.compare(
            (name, &layout),
            input,
            vec![0i32; w * h],
            |out| {
                let (c, p) = args();
                transform_into_with(be, KernelSelection::default(), c, p, w, out, 0);
            },
            wide_enabled.then_some(|out: &mut Vec<i32>| {
                let (c, p) = args();
                transform_into_with(be, ks, c, p, w, out, 0);
            }),
            |out, ()| assert_eq!(out, &expected, "{name}"),
        );
    }
}
