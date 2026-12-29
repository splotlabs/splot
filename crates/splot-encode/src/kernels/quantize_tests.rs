// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use proptest::prelude::*;
use splot_recon::{
    BitDepth, dequant_coefficient, max_quantizer_index, qm_weighted_quantizer, quantizer_value,
};

use super::super::{EncoderKernels, ScalarKernels, SimdKernels};
use super::Quantizer;

fn bit_depth(ten: bool) -> BitDepth {
    if ten { BitDepth::Ten } else { BitDepth::Eight }
}

/// A quantizer from § 7.14.2 table steps: `(quantizer, dc_q2, ac_q2, dq_denom, bit_depth)`.
fn quantizer(
    rounding: impl Strategy<Value = u32>,
) -> impl Strategy<Value = (Quantizer, u32, u32, u32, BitDepth)> {
    (any::<bool>(), 0u32..=1000, -64i32..=64, 0u32..=2, rounding).prop_map(
        |(ten, qindex, delta, denom_log2, rounding)| {
            let bd = bit_depth(ten);
            let qindex = qindex % (max_quantizer_index(bd) + 1);
            let (dc, ac) = (
                quantizer_value(qindex, delta, bd),
                quantizer_value(qindex, 0, bd),
            );
            let denom = 1 << denom_log2;
            (
                Quantizer::new(dc, ac, denom, bd, rounding).unwrap(),
                dc,
                ac,
                denom,
                bd,
            )
        },
    )
}

/// A [`quantizer`] weighted by random § 7.14.4 matrix weights in the
/// built-in range `30..=242`, and the weights.
fn weighted() -> impl Strategy<Value = ((Quantizer, u32, u32, u32, BitDepth), Vec<u8>)> {
    (
        quantizer(0u32..=128),
        proptest::collection::vec(30u8..=242, 1024),
    )
        .prop_map(|((q, dc, ac, denom, bd), weights)| {
            let q = q.with_weights(Some(&weights)).unwrap();
            ((q, dc, ac, denom, bd), weights)
        })
}

fn coefficient() -> impl Strategy<Value = i32> {
    prop_oneof![
        8 => -4096i32..=4096,
        4 => -(1i32 << 18)..=(1 << 18),
        1 => any::<i32>(),
    ]
}

fn coefficients() -> impl Strategy<Value = Vec<i32>> {
    prop_oneof![
        proptest::collection::vec(coefficient(), 16),
        proptest::collection::vec(coefficient(), 1..80),
        proptest::collection::vec(coefficient(), 1024),
    ]
}

fn run(k: &impl EncoderKernels, q: &Quantizer, coeffs: &[i32]) -> (Vec<i32>, Vec<i32>, usize) {
    let mut levels = vec![0; coeffs.len()];
    let mut dequant = vec![0; coeffs.len()];
    let nonzero = k
        .quantize(
            crate::test_simd_backend(),
            q,
            coeffs,
            &mut levels,
            &mut dequant,
        )
        .unwrap();
    (levels, dequant, nonzero)
}

fn run_error(
    k: &impl EncoderKernels,
    q: &Quantizer,
    coeffs: &[i32],
) -> (Vec<i32>, Vec<i32>, (usize, u64)) {
    let (mut levels, mut dequant) = (vec![0; coeffs.len()], vec![0; coeffs.len()]);
    let found = k
        .quantize_error(
            crate::test_simd_backend(),
            q,
            coeffs,
            &mut levels,
            &mut dequant,
        )
        .unwrap();
    (levels, dequant, found)
}

proptest! {
    #[test]
    fn simd_matches_scalar((q, ..) in quantizer(0u32..=128), coeffs in coefficients()) {
        prop_assert_eq!(run(&SimdKernels, &q, &coeffs), run(&ScalarKernels, &q, &coeffs));
    }

    #[test]
    fn error_matches_scalar_and_the_plain_quantizer((q, ..) in quantizer(0u32..=128), coeffs in coefficients()) {
        let (levels, dequant, (nonzero, sse)) = run_error(&SimdKernels, &q, &coeffs);
        prop_assert_eq!((levels.clone(), dequant.clone(), nonzero), run(&SimdKernels, &q, &coeffs));
        prop_assert_eq!((levels, dequant, (nonzero, sse)), run_error(&ScalarKernels, &q, &coeffs));
    }

    #[test]
    fn dequant_is_the_decoder_value_and_levels_are_in_range(
        (q, dc, ac, denom, bd) in quantizer(0u32..=128),
        coeffs in coefficients(),
    ) {
        let (levels, dequant, nonzero) = run(&SimdKernels, &q, &coeffs);
        prop_assert_eq!(nonzero, levels.iter().filter(|&&l| l != 0).count());
        for (i, (&level, &dq)) in levels.iter().zip(&dequant).enumerate() {
            let q2 = if i == 0 { dc } else { ac };
            prop_assert!(level.unsigned_abs() < crate::encoder_syntax::MAX_QUANT_MAGNITUDE);
            prop_assert!(u64::from(level.unsigned_abs()) * u64::from(q2) < 1 << 24);
            prop_assert_eq!(dq, dequant_coefficient(level, q2, denom, bd));
        }
    }

    #[test]
    fn rounding_one_half_picks_the_nearest_level(
        (q, dc, ac, denom, bd) in quantizer(Just(128u32)),
        coeffs in coefficients(),
    ) {
        let limit = (1i64 << (7 + bd.bits())) - 1;
        let (levels, dequant, _) = run(&SimdKernels, &q, &coeffs);
        for (i, ((&c, &level), &dq)) in coeffs.iter().zip(&levels).zip(&dequant).enumerate() {
            let (q2, max_level) = if i == 0 { (dc, q.dc.max_level) } else { (ac, q.ac.max_level) };
            if i64::from(c).abs() > limit {
                continue;
            }
            let distance = (i64::from(c) - i64::from(dq)).abs();
            for neighbour in [level - 1, level + 1] {
                if neighbour.unsigned_abs() <= max_level {
                    let other = dequant_coefficient(neighbour, q2, denom, bd);
                    prop_assert!(distance <= (i64::from(c) - i64::from(other)).abs(), "c={} level={} neighbour={}", c, level, neighbour);
                }
            }
        }
    }

    #[test]
    fn weighted_simd_matches_scalar_and_the_decoder(
        ((q, dc, ac, denom, bd), weights) in weighted(),
        coeffs in coefficients(),
    ) {
        let (levels, dequant, nonzero) = run(&SimdKernels, &q, &coeffs);
        prop_assert_eq!((levels.clone(), dequant.clone(), nonzero), run(&ScalarKernels, &q, &coeffs));
        prop_assert_eq!(run_error(&SimdKernels, &q, &coeffs), run_error(&ScalarKernels, &q, &coeffs));
        for (i, (&level, &dq)) in levels.iter().zip(&dequant).enumerate() {
            let q2 = qm_weighted_quantizer(if i == 0 { dc } else { ac }, i32::from(weights[i]));
            prop_assert_eq!(dq, dequant_coefficient(level, q2, denom, bd));
        }
    }

    #[test]
    fn rounding_zero_never_overshoots((q, ..) in quantizer(Just(0u32)), coeffs in coefficients()) {
        let (_, dequant, _) = run(&ScalarKernels, &q, &coeffs);
        for (&c, &dq) in coeffs.iter().zip(&dequant).filter(|&(&c, _)| c.unsigned_abs() < (1 << 15) - 1) {
            prop_assert!(i64::from(dq).abs() <= i64::from(c).abs());
        }
    }
}

#[test]
fn quantizes_a_known_block() {
    let q = Quantizer::new(64, 40, 1, BitDepth::Eight, 128).unwrap();
    let coeffs = [24, 5, -5, 2, -3, 0, 100, -100];
    let (levels, dequant, nonzero) = run(&SimdKernels, &q, &coeffs);
    assert_eq!(levels, [3, 1, -1, 0, -1, 0, 20, -20]);
    assert_eq!(dequant, [24, 5, -5, 0, -5, 0, 100, -100]);
    assert_eq!(nonzero, 6);
}

#[test]
fn rejects_invalid_parameters() {
    assert!(Quantizer::new(31, 40, 4, BitDepth::Eight, 128).is_err());
    assert!(Quantizer::new(64, 64, 3, BitDepth::Eight, 128).is_err());
    assert!(Quantizer::new(64, 64, 1, BitDepth::Eight, 129).is_err());
    assert!(Quantizer::new(64, 1 << 24, 1, BitDepth::Eight, 0).is_err());
    let q = Quantizer::new(64, 64, 1, BitDepth::Eight, 64).unwrap();
    assert!(
        SimdKernels
            .quantize(
                crate::test_simd_backend(),
                &q,
                &[0; 16],
                &mut [0; 15],
                &mut [0; 16]
            )
            .is_err()
    );
}

#[test]
fn denominator_follows_the_transform_area() {
    assert_eq!(Quantizer::dq_denom_without_tcq(4, 4), 1);
    assert_eq!(Quantizer::dq_denom_without_tcq(5, 4), 2);
    assert_eq!(Quantizer::dq_denom_without_tcq(5, 5), 2);
    assert_eq!(Quantizer::dq_denom_without_tcq(6, 5), 4);
    assert_eq!(Quantizer::dq_denom_without_tcq(2, 6), 1);
}

/// Every coefficient magnitude up to past the `Clip3` bound, for the smallest,
/// a mid, and the largest table steps.
#[test]
fn simd_matches_scalar_exhaustively() {
    for (bd, steps) in [
        (BitDepth::Eight, &[8, 40, 41, 1600][..]),
        (BitDepth::Ten, &[57, 64, 65, 245_760, (1 << 24) - 1][..]),
    ] {
        for &q2 in steps {
            for denom in [1, 2, 4, 8].into_iter().filter(|d| 8 * d <= q2) {
                let q = Quantizer::new(q2, q2, denom, bd, 128).unwrap();
                let bound = 1i32 << (7 + bd.bits());
                let cap = run(&SimdKernels, &q, &[bound]).0[0];
                assert_eq!(dequant_coefficient(cap, q2, denom, bd), bound - 1);
                assert!(dequant_coefficient(cap - 1, q2, denom, bd) < bound - 1);
                let coeffs: Vec<i32> = (-bound - 8..=bound + 8).collect();
                for chunk in coeffs.chunks(1024) {
                    assert_eq!(
                        run(&SimdKernels, &q, chunk),
                        run(&ScalarKernels, &q, chunk),
                        "q2={q2} denom={denom}"
                    );
                }
            }
        }
    }
}

/// Vectors of one magnitude around the first reconstruction level, at every
/// deadzone edge case, so the all-zero vector shortcut meets its bound.
#[test]
fn simd_matches_scalar_at_the_zero_bound() {
    for (bd, dc, ac) in [
        (BitDepth::Eight, 40, 41),
        (BitDepth::Eight, 1600, 1336),
        (BitDepth::Ten, 57, 245_760),
    ] {
        for (denom, rounding) in [(1, 0), (1, 1), (2, 64), (4, 127), (8, 128)] {
            let Ok(q) = Quantizer::new(dc, ac, denom, bd, rounding) else {
                continue;
            };
            let top = 3 * dc.max(ac) as i32 / 8 + 3;
            let coeffs: Vec<i32> = (0..=top)
                .flat_map(|a| [a; 8].into_iter().chain([-a; 8]))
                .collect();
            for chunk in coeffs.chunks(1024) {
                assert_eq!(
                    run(&SimdKernels, &q, chunk),
                    run(&ScalarKernels, &q, chunk),
                    "{dc} {ac} {denom} {rounding}"
                );
            }
        }
    }
}

#[test]
fn weight_table_can_end_inside_a_vector() {
    let weights = [24, 48, 31, 33, 72, 81, 127, 39, 68, 34, 96, 63, 23];
    let quantizer = Quantizer::new(160, 240, 2, BitDepth::Ten, 96)
        .unwrap()
        .with_weights(Some(&weights))
        .unwrap();
    let coefficients: [i32; 23] = core::array::from_fn(|i| (i as i32 - 11) * 317);
    assert_eq!(
        run(&SimdKernels, &quantizer, &coefficients),
        run(&ScalarKernels, &quantizer, &coefficients)
    );
    let mut simd_levels = vec![0; coefficients.len()];
    let mut scalar_levels = vec![0; coefficients.len()];
    let simd_nz = SimdKernels
        .quantize_levels(
            crate::test_simd_backend(),
            &quantizer,
            &coefficients,
            &mut simd_levels,
        )
        .unwrap();
    let scalar_nz = ScalarKernels
        .quantize_levels(
            crate::test_simd_backend(),
            &quantizer,
            &coefficients,
            &mut scalar_levels,
        )
        .unwrap();
    assert_eq!((simd_nz, simd_levels), (scalar_nz, scalar_levels));
}

/// Every tail length, including the switch to 16 lanes at 64, with asymmetric
/// values that reach the `Clip3` bound and the `i32` range.
#[test]
fn simd_matches_scalar_at_every_tail_length() {
    for (bd, dc, ac) in [
        (BitDepth::Eight, 40, 41),
        (BitDepth::Eight, 1600, 1336),
        (BitDepth::Ten, 57, 245_760),
        (BitDepth::Ten, 4_000, 3_000),
        (BitDepth::Ten, 64, 65),
    ] {
        let bound = 1i32 << (7 + bd.bits());
        let values = [
            bound,
            -bound - 1,
            bound - 1,
            -3,
            i32::MAX,
            7,
            i32::MIN,
            -bound + 2,
            ac as i32 / 8 + 1,
            0,
            -(dc as i32) / 3,
        ];
        for (denom, rounding) in [(1, 128), (2, 0), (4, 77), (8, 128)] {
            if dc.min(ac) < 8 * denom {
                continue;
            }
            let q = Quantizer::new(dc, ac, denom, bd, rounding).unwrap();
            for len in (1..=23).chain(63..=80) {
                for shift in 0..values.len() {
                    let coeffs: Vec<i32> = (0..len)
                        .map(|i| values[(i * 5 + shift) % values.len()])
                        .collect();
                    let (expected_levels, expected_dequant, expected_nz) =
                        run(&ScalarKernels, &q, &coeffs);
                    assert_eq!(
                        run(&SimdKernels, &q, &coeffs),
                        (expected_levels.clone(), expected_dequant, expected_nz),
                        "{dc} {ac} {denom} {rounding} len={len}"
                    );
                    let mut simd_levels = vec![0; len];
                    let mut scalar_levels = vec![0; len];
                    let simd_nz = SimdKernels
                        .quantize_levels(crate::test_simd_backend(), &q, &coeffs, &mut simd_levels)
                        .unwrap();
                    let scalar_nz = ScalarKernels
                        .quantize_levels(
                            crate::test_simd_backend(),
                            &q,
                            &coeffs,
                            &mut scalar_levels,
                        )
                        .unwrap();
                    assert_eq!(
                        (simd_levels.clone(), simd_nz),
                        (expected_levels, expected_nz),
                        "levels mismatch {dc} {ac} {denom} {rounding} len={len}"
                    );
                    assert_eq!(scalar_nz, expected_nz);
                    assert_eq!(scalar_levels, simd_levels);
                }
            }
        }
    }
}

#[test]
fn limited_energy_clamps_each_coefficient() {
    let mut coeffs = [3; 16];
    (coeffs[0], coeffs[9]) = (-10, 5);
    let sums = super::limited_energy(crate::test_simd_backend(), &coeffs, 16.0);
    assert_eq!(sums, [14.0 * 9.0 + 2.0 * 16.0, 14.0 * 9.0 + 125.0]);
}

#[test]
fn residual_energy_keeps_the_high_bit() {
    let residual: Vec<_> = (0..4096)
        .map(|i| if i % 2 == 0 { 1023 } else { -1023 })
        .collect();
    assert_eq!(
        super::residual_energy(crate::test_simd_backend(), &residual),
        4096 * 1023 * 1023
    );
}

#[test]
fn the_average_residual_is_that_of_the_rounded_average_prediction() {
    let source = |i: i32| (i * 37) % 1024;
    let predictions = [|i: i32| (i * 91 + 5) % 1024, |i: i32| (i * 53 + 700) % 1024];
    let [residual, mut other] = predictions.map(|prediction| {
        (0..64)
            .map(|i| source(i) - prediction(i))
            .collect::<Vec<_>>()
    });
    let sums = super::average_residual(crate::test_simd_backend(), &residual, &mut other);
    let [one, both] = predictions;
    let expected: Vec<_> = (0..64)
        .map(|i| source(i) - ((one(i) + both(i) + 1) >> 1))
        .collect();
    assert_eq!(other, expected);
    let energy = |residual: &[i32]| residual.iter().map(|v| (v * v) as u32).sum::<u32>();
    assert_eq!(sums, [energy(&residual), energy(&expected)]);
}
