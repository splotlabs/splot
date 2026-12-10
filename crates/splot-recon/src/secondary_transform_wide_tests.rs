// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::wide_kernels::WideKernels;
use crate::wide_kernels::test_support::{alternate, native_avx512};
use fearless_simd::Level;
use std::{hint::black_box, time::Instant};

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
/// and any coefficient count, in every kernel; on a host with AVX-512 also
/// through the bound kernel pointer.
#[test]
fn wide_secondary_sums_match_the_8_lane_sums() {
    let native = native_avx512();
    for kernel in IST_8X8_PACKED.iter().flatten().flatten() {
        for wide in [false, true] {
            for (count, seed) in [2, 8, 12, 16, 20, 24, 32].into_iter().zip(1..) {
                let coefs = coefs(count, wide, seed);
                let (narrow, wider) = baseline_simd!(simd => (
                    narrow_sums(simd, &kernel.pairs, &coefs, wide),
                    ist_8x8_sums_wide(simd, &kernel.pairs, &coefs, wide),
                ));
                assert_eq!(wider, narrow, "wide {wide} count {count}");
                if let Some(simd) = native {
                    let sums = WideKernels::of(simd).ist_8x8_sums;
                    assert_eq!(sums(&kernel.pairs, &coefs, wide), narrow, "native");
                }
            }
        }
    }
}

/// Run on one pinned core of an AVX-512 host. Each sample is one 8x8 sum.
#[test]
#[ignore = "native AVX-512 timing"]
fn measure_wide_secondary_sums() {
    const ITERATIONS: u32 = 1 << 18;
    let level = Level::new();
    let avx2 = level.as_avx2().expect("AVX2 required");
    let avx512 = level.as_avx512().expect("AVX-512 required");
    let pairs = &IST_8X8_PACKED[0][0][0].pairs;
    let sums = WideKernels::of(avx512).ist_8x8_sums;
    let ns = |run: &dyn Fn() -> [i32; IST_8X8_WIDTH]| {
        let start = Instant::now();
        for _ in 0..ITERATIONS {
            black_box(run());
        }
        start.elapsed().as_secs_f64() * 1.0e9 / f64::from(ITERATIONS)
    };
    println!("inputs,coefficients,round,avx2_ns,avx512_ns");
    for wide in [false, true] {
        for count in [2, 8, 16, 24, 32] {
            let coefs = coefs(count, wide, 1);
            let narrow =
                || ns(&|| avx2.vectorize(|| narrow_sums(avx2, pairs, black_box(&coefs), wide)));
            let wider = || ns(&|| sums(pairs, black_box(&coefs), wide));
            let inputs = if wide { "wide" } else { "16-bit" };
            alternate(&format!("{inputs},{count}"), narrow, wider);
        }
    }
}

impl crate::wide_kernels::catalog::RegisteredFixture for crate::wide_kernels::IstSumsFn {
    fn cases(row: &crate::wide_kernels::catalog::Row, entry: Option<Self>) {
        let pairs = &IST_8X8_PACKED[0][0][0].pairs;
        for wide in [false, true] {
            let coefs = coefs(32, wide, 1);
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
                        i32::from(pair[2 * column]) * c[0] + i32::from(pair[2 * column + 1]) * c[1]
                    })
                    .sum()
            });
            let shape = if wide { "wide" } else { "i16" };
            let layout = format!(
                r#""sample_type":"i32","shape":[32,48],"wide_coefficients":{wide},"outputs_per_call":48"#
            );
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
