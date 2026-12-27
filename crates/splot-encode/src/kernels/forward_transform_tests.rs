// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use proptest::prelude::*;
use splot_recon::{
    BitDepth, DpcmDirection, InverseTransform1dType, InverseTransform2d, InverseTransform2dDim,
    InverseTransform2dOuter, inverse_transform_2d_outer_with, inverse_transform_2d_with,
    quantizer_value, transform_shift,
};

use super::super::{EncoderKernels, Quantizer, ScalarKernels, SimdKernels};
use super::{
    EXTRA_BITS, ForwardTransform2d, KINDS, MATRICES, MatrixPlan, forward_lossless_4x4,
    matrix_index, pair_sum_scalar, pair_sum_simd,
};

/// The 25 AV2 `TX_SIZES_ALL` shapes as `(log2W, log2H)`.
const SHAPES: [(u32, u32); 25] = [
    (2, 2),
    (3, 3),
    (4, 4),
    (5, 5),
    (6, 6),
    (2, 3),
    (3, 2),
    (3, 4),
    (4, 3),
    (4, 5),
    (5, 4),
    (5, 6),
    (6, 5),
    (2, 4),
    (4, 2),
    (3, 5),
    (5, 3),
    (4, 6),
    (6, 4),
    (2, 5),
    (5, 2),
    (3, 6),
    (6, 3),
    (2, 6),
    (6, 2),
];

fn bit_depth(ten: bool) -> BitDepth {
    if ten { BitDepth::Ten } else { BitDepth::Eight }
}

/// A deterministic xorshift residual source in `-(2^bits - 1)..=2^bits - 1`.
struct Residuals(u64);

impl Residuals {
    fn next(&mut self, bits: u32) -> i32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        let span = (1u64 << (bits + 1)) - 1;
        (self.0 % span) as i32 - ((1 << bits) - 1)
    }

    fn block(&mut self, len: usize, bits: u32) -> Vec<i32> {
        (0..len).map(|_| self.next(bits)).collect()
    }
}

/// Runs the decoder inverse on `coeffs` and returns the largest distance from
/// the (pair-averaged) residual.
fn round_trip_error(
    shape: (u32, u32),
    row: InverseTransform2dDim,
    col: InverseTransform2dDim,
    bd: BitDepth,
    residual: &[i32],
    coeffs: &[i32],
) -> f64 {
    let (row_shift, col_shift) = transform_shift(shape.0, shape.1).unwrap();
    let params = InverseTransform2d {
        log2_width: shape.0,
        log2_height: shape.1,
        lossless: false,
        row_type: row,
        col_type: col,
        row_shift,
        col_shift,
        bit_depth: bd,
    };
    let mut out = vec![0i32; coeffs.len()];
    inverse_transform_2d_with(crate::test_simd_backend(), &params, coeffs, &mut out).unwrap();
    let (px, py) = (usize::from(shape.0 > 5), usize::from(shape.1 > 5));
    let (w, h) = (1usize << shape.0.min(5), 1usize << shape.1.min(5));
    let mut worst = 0.0f64;
    for y in 0..h {
        for x in 0..w {
            let mut sum = 0.0;
            for dy in 0..=py {
                for dx in 0..=px {
                    sum += f64::from(residual[((y << py) + dy) * (w << px) + (x << px) + dx]);
                }
            }
            let target = sum / f64::from(1u32 << (px + py));
            worst = worst.max((f64::from(out[y * w + x]) - target).abs());
        }
    }
    worst
}

/// The decoder inverse returns the residual within 1, or within 2 of the
/// pair-averaged residual for a 64-sample side (the 10-bit worst case; 8-bit
/// stays within 1).
#[test]
fn round_trip_through_the_decoder_inverse() {
    let mut rng = Residuals(0x9E37_79B9_7F4A_7C15);
    let mut worst_by_shape = [0.0f64; SHAPES.len()];
    for (slot, &shape) in worst_by_shape.iter_mut().zip(&SHAPES) {
        for row in KINDS {
            for col in KINDS {
                for ten in [false, true] {
                    let bd = bit_depth(ten);
                    let tx = ForwardTransform2d::new(shape.0, shape.1, row, col, bd).unwrap();
                    let residual = rng.block(tx.residual_len(), u32::from(bd.bits()));
                    let mut coeffs = vec![0i32; tx.coeff_width() * tx.coeff_height()];
                    SimdKernels
                        .forward_transform_2d(
                            crate::test_simd_backend(),
                            &tx,
                            &residual,
                            &mut coeffs,
                        )
                        .unwrap();
                    *slot = slot.max(round_trip_error(shape, row, col, bd, &residual, &coeffs));
                }
            }
        }
    }
    for (&shape, &worst) in SHAPES.iter().zip(&worst_by_shape) {
        let tolerance = if shape.0 > 5 || shape.1 > 5 { 2.0 } else { 1.0 };
        assert!(worst <= tolerance, "{shape:?} round-trip error {worst}");
    }
}

#[test]
fn energy_is_preserved() {
    let mut rng = Residuals(0x0123_4567_89AB_CDEF);
    for &shape in SHAPES.iter().filter(|s| s.0 <= 5 && s.1 <= 5) {
        let (row_shift, col_shift) = transform_shift(shape.0, shape.1).unwrap();
        let odd = shape.0.abs_diff(shape.1) % 2 == 1;
        let unit = f64::from(1u32 << 12)
            * f64::from(1u32 << (shape.0 + shape.1)).sqrt()
            * if odd { 2896.0 / 4096.0 } else { 1.0 }
            / f64::from(1u32 << (row_shift + col_shift));
        for row in KINDS {
            for col in KINDS {
                let tx =
                    ForwardTransform2d::new(shape.0, shape.1, row, col, BitDepth::Ten).unwrap();
                let residual = rng.block(tx.residual_len(), 9);
                let mut coeffs = vec![0i32; residual.len()];
                ScalarKernels
                    .forward_transform_2d(crate::test_simd_backend(), &tx, &residual, &mut coeffs)
                    .unwrap();
                let input: f64 = residual.iter().map(|&v| f64::from(v).powi(2)).sum();
                let output: f64 = coeffs.iter().map(|&c| (f64::from(c) * unit).powi(2)).sum();
                let ratio = output / input;
                assert!(
                    (0.95..=1.05).contains(&ratio),
                    "{shape:?} {row:?} {col:?} energy ratio {ratio}"
                );
            }
        }
    }
}

#[test]
fn flat_residual_is_dc_only() {
    let dct = InverseTransform2dDim::Kernel(InverseTransform1dType::Dct);
    let tx = ForwardTransform2d::new(2, 2, dct, dct, BitDepth::Eight).unwrap();
    let mut coeffs = [0i32; 16];
    ScalarKernels
        .forward_transform_2d(crate::test_simd_backend(), &tx, &[4; 16], &mut coeffs)
        .unwrap();
    assert_eq!(coeffs[0], 128, "the decoder maps a DC of 128 to a flat 4");
    assert!(coeffs[1..].iter().all(|&c| c == 0), "{coeffs:?}");
}

#[test]
fn column_norms_bound_the_intermediate_range() {
    for kind in KINDS {
        for log2n in 2..=5u32 {
            for rescaled in [false, true] {
                let n = 1usize << log2n;
                let m = &MATRICES[matrix_index(kind, log2n, rescaled)].raw;
                let limit = 1.25
                    * f64::from(1u32 << (6 + EXTRA_BITS + log2n))
                    * if rescaled { 4096.0 / 2896.0 } else { 1.0 };
                for k in 0..n {
                    let l1: i64 = (0..n).map(|x| i64::from(m[x * n + k].abs())).sum();
                    assert!(
                        (l1 as f64) <= limit,
                        "{kind:?} n={n} column {k} L1 {l1} > {limit}"
                    );
                }
            }
        }
    }
}

/// The values that [`products`](super::products) takes as 16-bit ones, at the
/// largest residuals of each shape, type and bit depth.
#[test]
fn narrow_products_get_16_bit_values() {
    for &(log2w, log2h) in &SHAPES {
        for (row, col) in KINDS
            .into_iter()
            .flat_map(|row| KINDS.map(|col| (row, col)))
        {
            for bd in [BitDepth::Eight, BitDepth::Ten] {
                let tx = ForwardTransform2d::new(log2w, log2h, row, col, bd).unwrap();
                let (w, h) = (tx.coeff_width(), tx.coeff_height());
                let pairs = tx.residual_len() / (w * h);
                let residual = ((1i64 << bd.bits()) - 1) * pairs as i64;
                let weight = |x: usize, k: usize| i64::from(tx.row.raw[x * w + k].abs());
                let norm = |k| (0..w).map(|x| weight(x, k)).sum::<i64>();
                let norm = (0..w).map(norm).max().unwrap();
                let middle =
                    (norm * residual + i64::from(tx.row_shift.offset)) >> tx.row_shift.bits;
                let largest = |plan: &MatrixPlan, value: i64, n: usize, to: usize| match plan {
                    MatrixPlan::Diagonal(_) => 0,
                    _ if n < to => 0,
                    MatrixPlan::Symmetric { .. } => value * 2 * (n / to) as i64,
                    MatrixPlan::Dense { .. } => value,
                };
                let row_pass = largest(&tx.row.plan, residual, w, 8);
                let column_pass = largest(&tx.col.plan, middle, h, 16);
                assert!(
                    row_pass.max(column_pass) <= i64::from(i16::MAX),
                    "{log2w}x{log2h} {row:?}/{col:?} {bd:?}: {row_pass} {column_pass}"
                );
            }
        }
    }
    for matrix in MATRICES.iter() {
        let diagonal = matches!(matrix.plan, MatrixPlan::Diagonal(_));
        let fits = |&weight: &i32| i16::try_from(weight).is_ok();
        assert!(diagonal || matrix.raw.iter().all(fits));
    }
}

/// A residual with all its energy in one coefficient is the first to get a level.
#[test]
fn residuals_below_the_empty_energy_have_no_level() {
    for (&(log2w, log2h), kind) in SHAPES
        .iter()
        .flat_map(|shape| KINDS.map(|kind| (shape, kind)))
    {
        for (bd, qindex) in [(BitDepth::Eight, 120), (BitDepth::Ten, 255)] {
            let tx = ForwardTransform2d::new(log2w, log2h, kind, kind, bd).unwrap();
            let (w, h) = (tx.coeff_width(), tx.coeff_height());
            let q2 = quantizer_value(qindex, 0, bd);
            let dq_denom = Quantizer::dq_denom_without_tcq(log2w, log2h);
            let quantizer = Quantizer::new(q2, q2, dq_denom, bd, 84).unwrap();
            for k in 0..w.max(h) {
                let at = |i: usize| {
                    let x = ((i & ((1 << log2w) - 1)) * w) >> log2w;
                    let y = ((i >> log2w) * h) >> log2h;
                    let [row, col] = [tx.row.raw[x * w + k % w], tx.col.raw[y * h + k % h]];
                    f64::from(row) * f64::from(col)
                };
                let basis: Vec<f64> = (0..1usize << (log2w + log2h)).map(at).collect();
                let norm = basis.iter().map(|b| b * b).sum::<f64>().sqrt();
                let count = |energy: f64| {
                    let scale = energy.sqrt() / norm;
                    let residual: Vec<i32> = basis.iter().map(|b| (b * scale) as i32).collect();
                    let [mut coeffs, mut levels] = [0; 2].map(|zero| vec![zero; w * h]);
                    SimdKernels
                        .forward_transform_2d(
                            crate::test_simd_backend(),
                            &tx,
                            &residual,
                            &mut coeffs,
                        )
                        .unwrap();
                    SimdKernels
                        .quantize_levels(
                            crate::test_simd_backend(),
                            &quantizer,
                            &coeffs,
                            &mut levels,
                        )
                        .unwrap()
                };
                let limit = f64::from(Quantizer::empty_energy(q2, dq_denom, 84));
                let label = format!("{log2w}x{log2h} {kind:?} {bd:?} {k}");
                assert_eq!(count(limit), 0, "{label}");
                assert!(count(1.5 * limit) > 0 || qindex < 255, "{label}");

                let rdoq_q = Quantizer::new(q2, q2, dq_denom, bd, 128).unwrap();
                let rdoq_limit = f64::from(Quantizer::empty_energy(q2, dq_denom, 128));
                let tcq_limit = f64::from(Quantizer::empty_energy_tcq(q2, dq_denom));
                for (tag, energy, tcq) in [("rdoq", rdoq_limit, false), ("tcq", tcq_limit, true)] {
                    let scale = energy.sqrt() / norm;
                    let residual: Vec<i32> = basis.iter().map(|b| (b * scale) as i32).collect();
                    let [mut coeffs, mut levels] = [0; 2].map(|zero| vec![zero; w * h]);
                    SimdKernels
                        .forward_transform_2d(
                            crate::test_simd_backend(),
                            &tx,
                            &residual,
                            &mut coeffs,
                        )
                        .unwrap();
                    if tcq {
                        assert!(
                            coeffs
                                .iter()
                                .all(|&c| u64::from(c.unsigned_abs()) * 16 * u64::from(dq_denom)
                                    < u64::from(q2)),
                            "{label} {tag}"
                        );
                    } else {
                        let nz = SimdKernels
                            .quantize_levels(
                                crate::test_simd_backend(),
                                &rdoq_q,
                                &coeffs,
                                &mut levels,
                            )
                            .unwrap();
                        assert_eq!(nz, 0, "{label} {tag}");
                    }
                }
            }
        }
    }
}

#[test]
fn matrix_classification_detects_diagonal_and_recursive_symmetry() {
    for kind in KINDS {
        for log2n in 2..=5u32 {
            for rescaled in [false, true] {
                let plan = &MATRICES[matrix_index(kind, log2n, rescaled)].plan;
                let expect_diag = kind == InverseTransform2dDim::Identity;
                let expect_sym = kind == InverseTransform2dDim::Kernel(InverseTransform1dType::Dct)
                    || (!expect_diag && log2n == 5);
                match plan {
                    MatrixPlan::Diagonal(_) => assert!(expect_diag, "{kind:?} {log2n} {rescaled}"),
                    MatrixPlan::Symmetric { .. } => {
                        assert!(expect_sym, "{kind:?} {log2n} {rescaled}");
                    }
                    MatrixPlan::Dense { .. } => {
                        assert!(!expect_diag && !expect_sym, "{kind:?} {log2n} {rescaled}");
                    }
                }
            }
        }
    }
}

#[test]
fn simd_matches_scalar_all_shapes_kinds_and_depths() {
    let mut rng = Residuals(0xCAFE_BABE_1234_5678);
    for &(log2w, log2h) in &SHAPES {
        for row in KINDS {
            for col in KINDS {
                for ten in [false, true] {
                    let bd = bit_depth(ten);
                    let tx = ForwardTransform2d::new(log2w, log2h, row, col, bd).unwrap();
                    let residual = rng.block(tx.residual_len(), u32::from(bd.bits()));
                    let mut scalar = vec![0i32; tx.coeff_width() * tx.coeff_height()];
                    let mut simd = scalar.clone();
                    ScalarKernels
                        .forward_transform_2d(
                            crate::test_simd_backend(),
                            &tx,
                            &residual,
                            &mut scalar,
                        )
                        .unwrap();
                    SimdKernels
                        .forward_transform_2d(crate::test_simd_backend(), &tx, &residual, &mut simd)
                        .unwrap();
                    assert_eq!(scalar, simd, "{log2w}x{log2h} {row:?}/{col:?} {bd:?}");
                }
            }
        }
    }
}

#[test]
fn rejects_bad_shapes_and_buffers() {
    let dct = InverseTransform2dDim::Kernel(InverseTransform1dType::Dct);
    assert!(ForwardTransform2d::new(7, 2, dct, dct, BitDepth::Eight).is_err());
    assert!(ForwardTransform2d::new(2, 1, dct, dct, BitDepth::Eight).is_err());
    let tx = ForwardTransform2d::new(6, 6, dct, dct, BitDepth::Eight).unwrap();
    assert_eq!(tx.residual_len(), 4096);
    let mut coeffs = [0i32; 1024];
    assert!(
        SimdKernels
            .forward_transform_2d(crate::test_simd_backend(), &tx, &[0; 1024], &mut coeffs)
            .is_err()
    );
    assert!(
        ScalarKernels
            .forward_transform_2d(
                crate::test_simd_backend(),
                &tx,
                &[0; 4096],
                &mut coeffs[..16]
            )
            .is_err()
    );
}

fn kind() -> impl Strategy<Value = InverseTransform2dDim> {
    (0..KINDS.len()).prop_map(|i| KINDS[i])
}

proptest! {
    #[test]
    fn simd_matches_scalar(shape in 0..SHAPES.len(), row in kind(), col in kind(), ten: bool, seed: u64) {
        let (log2w, log2h) = SHAPES[shape];
        let bd = bit_depth(ten);
        let tx = ForwardTransform2d::new(log2w, log2h, row, col, bd).unwrap();
        let residual = Residuals(seed | 1).block(tx.residual_len(), u32::from(bd.bits()));
        let mut scalar = vec![0i32; tx.coeff_width() * tx.coeff_height()];
        let mut simd = scalar.clone();
        ScalarKernels.forward_transform_2d(crate::test_simd_backend(), &tx, &residual, &mut scalar).unwrap();
        SimdKernels.forward_transform_2d(crate::test_simd_backend(), &tx, &residual, &mut simd).unwrap();
        prop_assert_eq!(scalar, simd);
    }

    /// The pair sums wrap identically over the whole `i32` range.
    #[test]
    fn pair_sum_simd_matches_scalar(side in 2u32..=6, vertical: bool, seed: u64) {
        let (log2w, log2h) = if vertical { (side, 6) } else { (6, side) };
        let dct = InverseTransform2dDim::Kernel(InverseTransform1dType::Dct);
        let tx = ForwardTransform2d::new(log2w, log2h, dct, dct, BitDepth::Eight).unwrap();
        let mut rng = Residuals(seed | 1);
        let residual: Vec<i32> = (0..tx.residual_len())
            .map(|_| {
                rng.next(0);
                (rng.0 >> 32) as i32
            })
            .collect();
        let mut scalar = vec![0i32; tx.coeff_width() * tx.coeff_height()];
        let mut simd = scalar.clone();
        pair_sum_scalar(&tx, &residual, &mut scalar);
        pair_sum_simd(crate::test_simd_backend(), &tx, &residual, &mut simd);
        prop_assert_eq!(scalar, simd);
    }
}

/// The RDOQ multiplier relies on a flat residual's coefficient energy being
/// `64 / dqDenom^2` times its sample energy at every size.
#[test]
fn coefficient_energy_gain_is_64_over_dq_denom_squared() {
    let dct = InverseTransform2dDim::Kernel(splot_recon::InverseTransform1dType::Dct);
    for log2_w in 2..=6u32 {
        for log2_h in (2..=6u32).filter(|h| h.abs_diff(log2_w) <= 2) {
            let forward =
                ForwardTransform2d::new(log2_w, log2_h, dct, dct, BitDepth::Eight).unwrap();
            let residual = vec![10; 1 << (log2_w + log2_h)];
            let mut coeffs = vec![0; forward.coeff_width() * forward.coeff_height()];
            ScalarKernels
                .forward_transform_2d(crate::test_simd_backend(), &forward, &residual, &mut coeffs)
                .unwrap();
            let energy = |v: &[i32]| v.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>();
            let dq = f64::from(Quantizer::dq_denom_without_tcq(log2_w, log2_h));
            let gain = energy(&coeffs) / energy(&residual) * dq * dq / 64.0;
            assert!((gain - 1.0).abs() < 0.01, "{log2_w}x{log2_h}: {gain}");
        }
    }
}

proptest! {
    /// The lossless forward transform inverts the decoder's § 7.15.2.2 inverse
    /// exactly for every 10-bit residual.
    #[test]
    fn lossless_walsh_hadamard_round_trips_exactly(
        residual in proptest::array::uniform16(-1023i32..=1023),
    ) {
        let levels = forward_lossless_4x4(crate::test_simd_backend(), &residual, None);
        let dequant: Vec<i32> = levels.iter().map(|&level| level * 8).collect();
        let params = InverseTransform2d {
            log2_width: 2,
            log2_height: 2,
            lossless: true,
            row_type: InverseTransform2dDim::Kernel(InverseTransform1dType::Dct),
            col_type: InverseTransform2dDim::Kernel(InverseTransform1dType::Dct),
            row_shift: 0,
            col_shift: 0,
            bit_depth: BitDepth::Ten,
        };
        let mut out = vec![0; 16];
        inverse_transform_2d_with(crate::test_simd_backend(), &params, &dequant, &mut out).unwrap();
        prop_assert_eq!(out, residual.to_vec());
    }

    /// With DPCM, the § 7.14.4 inverse transform and cumulative sum give back
    /// every 10-bit residual exactly in both directions.
    #[test]
    fn lossless_dpcm_round_trips_exactly(
        residual in proptest::array::uniform16(-1023i32..=1023),
        vertical: bool,
    ) {
        let dpcm = if vertical { DpcmDirection::Vertical } else { DpcmDirection::Horizontal };
        let levels = forward_lossless_4x4(crate::test_simd_backend(), &residual, Some(dpcm));
        let dequant: Vec<i32> = levels.iter().map(|&level| level * 8).collect();
        let dct = InverseTransform2dDim::Kernel(InverseTransform1dType::Dct);
        let params = InverseTransform2dOuter {
            log2_width: 2,
            log2_height: 2,
            lossless: true,
            plane_tx_type_is_idtx: false,
            row_type: dct,
            col_type: dct,
            row_shift: 0,
            col_shift: 0,
            bit_depth: BitDepth::Ten,
            dpcm: Some(dpcm),
        };
        let mut out = vec![0; 16];
        inverse_transform_2d_outer_with(crate::test_simd_backend(), &params, &dequant, &mut out, &mut [7; 1024]).unwrap();
        prop_assert_eq!(out, residual.to_vec());
    }
}

#[test]
#[ignore = "isolated kernel timings"]
fn encoder_kernel_timings_pair_sum() {
    use std::hint::black_box;

    use super::super::timings::{
        kernel_timing::fingerprint,
        registration::{Implementation, Workload},
    };

    for depth in [BitDepth::Eight, BitDepth::Ten] {
        let dct = InverseTransform2dDim::Kernel(InverseTransform1dType::Dct);
        for (lw, lh) in [(6, 4), (2, 6), (3, 6), (4, 6), (5, 6), (6, 6)] {
            let tx = ForwardTransform2d::new(lw, lh, dct, dct, depth).unwrap();
            let input = Residuals(7).block(1 << (lw + lh), u32::from(depth.bits()));
            let [w, h] = [1 << lw, 1 << lh];
            let [cw, ch] = [tx.coeff_width(), tx.coeff_height()];
            let count = cw * ch;
            let initial = || vec![i32::MAX; count + 1];
            let case = Workload::new(
                depth,
                &format!("pair_sum/{w}x{h}"),
                "pair-sum",
                format_args!(
                    r#""shape":[{w},{h}],"coefficient_shape":[{cw},{ch}],"sample_bytes":4,"seed":7,"guard":{},"blocks_per_call":1,"pixels_per_call":{}"#,
                    i32::MAX,
                    w * h
                ),
                || {
                    fingerprint(
                        input
                            .iter()
                            .copied()
                            .chain(initial())
                            .flat_map(i32::to_le_bytes),
                    )
                },
            );
            let backend = crate::test_simd_backend();
            case.pair(
                Implementation::with_v4("encoder-pair-sum", w == 64),
                initial,
                |dst| pair_sum_scalar(&tx, black_box(&input), &mut dst[..count]),
                |dst| pair_sum_simd(backend, &tx, black_box(&input), &mut dst[..count]),
            );
        }
    }
}
