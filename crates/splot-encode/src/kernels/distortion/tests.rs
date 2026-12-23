// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_recon::ReconSample;

use crate::kernels::{bytes, tail_lengths, test_samples};
use proptest::prelude::*;

use super::super::{BlockDims, EncoderKernels, ScalarKernels, SimdKernels};

/// Pseudo-random samples with the extremes of 8 bits for `u8` and 10 for `u16`.
fn samples<T: ReconSample>(len: usize, seed: u32) -> Vec<T> {
    let bits = if T::MAX_VALUE == 255 { 8 } else { 10 };
    let samples = test_samples(len, bits, seed).into_iter();
    samples.map(|x| T::try_from_u16(x).unwrap()).collect()
}

fn side() -> impl Strategy<Value = usize> {
    (2u32..=8).prop_map(|log2| 1usize << log2)
}

/// The SAD, SSE, SATD and residual of a block.
fn costs<A: ReconSample, B: ReconSample>(
    kernels: &impl EncoderKernels,
    (a, sa): (&[A], usize),
    (b, sb): (&[B], usize),
    dims: BlockDims,
) -> (u32, u64, u64, Vec<i32>) {
    let mut residual = vec![i32::MAX; dims.width() * dims.height()];
    kernels.residual(a, sa, b, sb, dims, &mut residual);
    (
        kernels.sad(a, sa, b, sb, dims),
        kernels.sse(a, sa, b, sb, dims),
        kernels.satd(a, sa, b, sb, dims),
        residual,
    )
}

fn check_block<A: ReconSample, B: ReconSample>(
    (w, h): (usize, usize),
    (sa, sb): (usize, usize),
    seed: u32,
) {
    let dims = BlockDims::new(w, h).unwrap();
    let a: Vec<A> = samples((h - 1) * sa + w, seed);
    let b: Vec<B> = samples((h - 1) * sb + w, !seed);
    let (a, b) = ((&a[..], sa), (&b[..], sb));
    assert!(
        costs(&SimdKernels, a, b, dims) == costs(&ScalarKernels, a, b, dims),
        "{w}x{h}, strides {sa} and {sb}, seed {seed}"
    );
}

fn check_sad_row<A: ReconSample, B: ReconSample>(
    (w, h): (usize, usize),
    (sa, sb): (usize, usize),
    (count, spare): (usize, usize),
    seed: u32,
) {
    let dims = BlockDims::new(w, h).unwrap();
    let a: Vec<A> = samples((h - 1) * sa + w, seed);
    let b: Vec<B> = samples((h - 1) * sb + w + count + spare, !seed);
    let (mut simd, mut scalar) = (vec![0; count], vec![1; count]);
    SimdKernels.sad_row(&a, sa, &b, sb, dims, &mut simd);
    ScalarKernels.sad_row(&a, sa, &b, sb, dims, &mut scalar);
    assert_eq!(simd, scalar, "{w}x{h}, strides {sa} and {sb}, seed {seed}");
}

proptest! {
    #[test]
    fn intra_costs_match_scalar(
        stride in 8usize..=128, sb in 8usize..=128, seed in any::<u32>(),
        (above, left) in any::<([u8; 8], [u8; 8])>(),
    ) {
        for (w, h) in [(8, 8), (4, 4), (4, 16), (16, 4), (16, 8), (16, 16)] {
            let (sa, dims) = (stride.max(w), BlockDims::new(w, h).unwrap());
            let a = test_samples((h - 1) * sa + w, if w == 8 { 8 } else { 10 }, seed);
            let (top, side, dc) = if w == 8 {
                let dc = (above.iter().chain(&left).map(|&x| u16::from(x)).sum::<u16>() + 8) / 16;
                (above.map(u16::from).to_vec(), left.map(u16::from).to_vec(), dc)
            } else {
                (test_samples(w, 10, !seed), test_samples(h, 10, seed >> 1), seed as u16 & 1023)
            };
            let [sad, satd] = if w == 8 {
                let (src, b) = (bytes(&a), test_samples(7 * sb + 8, 8, !seed));
                let cost = super::satd8x8((&src[..], sa), (&bytes(&b)[..], sb));
                prop_assert_eq!(cost, ScalarKernels.satd(&a, sa, &b, sb, dims));
                [true, false].map(|sad| super::intra_costs8x8((&src, sa), above, left, sad))
            } else {
                [true, false].map(|sad| super::intra_costs((&a[..], sa), &top[..], &side[..], dc, sad))
            };
            for mode in 0..3 {
                let pred = (0..w * h).map(|i| [dc, top[i % w], side[i / w]][mode]).collect::<Vec<_>>();
                prop_assert_eq!(sad[mode], ScalarKernels.sad(&a, sa, &pred, w, dims));
                prop_assert_eq!(u64::from(satd[mode]), ScalarKernels.satd(&a, sa, &pred, w, dims));
            }
        }
    }

    #[test]
    fn block_kernels_match_scalar(
        size in (side(), side()), pads in (0usize..70, 0usize..70), seed in any::<u32>(),
        count in 0usize..20, spare in 0usize..10,
    ) {
        let strides = |width| (width + pads.0, width + pads.1);
        check_block::<u8, u8>(size, strides(size.0), seed);
        check_block::<u8, u16>(size, strides(size.0), seed);
        check_block::<u16, u16>(size, strides(size.0), seed);
        let narrow = (4 << (seed % 2), size.1);
        check_sad_row::<u8, u8>(narrow, strides(narrow.0), (count, spare), seed);
        check_sad_row::<u8, u16>(narrow, strides(narrow.0), (count, spare), seed);
        check_sad_row::<u16, u16>(narrow, strides(narrow.0), (count, spare), seed);
    }
}

fn check_flat_costs(kernels: &impl EncoderKernels, (w, h): (usize, usize)) {
    let dims = BlockDims::new(w, h).unwrap();
    let area = (w * h) as u64;
    let [src, pred] = [300u16, 297].map(|sample| vec![sample; w * h]);
    assert_eq!(u64::from(kernels.sad(&src, w, &pred, w, dims)), 3 * area);
    assert_eq!(kernels.sse(&src, w, &pred, w, dims), 9 * area);
    let satd = kernels.satd(&src, w, &pred, w, dims);
    assert_eq!(satd, 3 * area, "flat SATD at {w}x{h}");
}

#[test]
fn constant_difference_values() {
    for fast in [false, true] {
        let byte = super::intra_costs8x8((&[255; 64], 8), [0; 8], [0; 8], fast);
        assert_eq!(byte, [64 * 255; 3]);
        let intra = super::intra_costs((&[1023u16; 64], 8), &[0; 8], &[0; 8], 0, fast);
        assert_eq!(intra, [64 * 1023; 3]);
    }
    for size in [(4, 4), (8, 8), (16, 4), (128, 128), (256, 256)] {
        check_flat_costs(&ScalarKernels, size);
        check_flat_costs(&SimdKernels, size);
    }
}

#[test]
fn satd_of_one_hadamard_basis_is_one_coefficient() {
    for (w, h) in [(4, 4), (8, 8), (8, 16), (16, 8), (16, 16)] {
        let dims = BlockDims::new(w, h).unwrap();
        let a = [110u8, 90].repeat(w * h / 2);
        let b = vec![100u16; w * h];
        assert_eq!(ScalarKernels.satd(&a, w, &b, w, dims), 10 * (w * h) as u64);
        assert_eq!(SimdKernels.satd(&a, w, &b, w, dims), 10 * (w * h) as u64);
    }
}

#[test]
fn rejects_unsupported_sizes() {
    assert!(BlockDims::new(2, 4).is_err());
    assert!(BlockDims::new(12, 4).is_err());
    assert!(BlockDims::new(4, 512).is_err());
}

/// Rows of two lengths, and the absolute differences of the shorter one.
fn check_rows<A: ReconSample, B: ReconSample>() {
    for len in tail_lengths(16) {
        let (a, b): (Vec<A>, Vec<B>) = (samples(len, 1), samples(len + 3, 2));
        let sse = ScalarKernels.sse_row(&a, &b);
        assert_eq!(SimdKernels.sse_row(&a, &b), sse, "{len}");
        assert_eq!(SimdKernels.sse_row(&b, &a), sse, "{len}");
        let pairs = a.iter().zip(&b);
        let diffs: Vec<_> = pairs
            .map(|(a, b)| a.to_u16().abs_diff(b.to_u16()))
            .collect();
        let sum = diffs.iter().copied().map(u32::from).sum();
        let max = diffs.into_iter().max().unwrap_or(0);
        assert_eq!(super::abs_diff_row(&a, &b[..len]), (sum, max), "{len}");
    }
}

#[test]
fn row_kernels_match_scalar_at_every_tail_length() {
    check_rows::<u8, u8>();
    check_rows::<u8, u16>();
    check_rows::<u16, u16>();
}

/// The largest difference of a sample type at the accumulator limits.
fn check_largest_difference<T: ReconSample>(value: u16) {
    let n = 65_537;
    let (a, b) = (vec![0u16; n], vec![T::try_from_u16(value).unwrap(); n]);
    let square = u64::from(value).pow(2);
    assert_eq!(
        super::moments8x8(&b, 8),
        (u64::from(value) * 64, square * 64)
    );
    for len in [16, 17, 32_767, 32_768, 32_769, n] {
        assert_eq!(SimdKernels.sse_row(&a[..len], &b), square * len as u64);
        let sum = u32::from(value) * len as u32;
        assert_eq!(super::abs_diff_row(&a[..len], &b[..len]), (sum, value));
    }
    for (w, h) in [(256, 256), (128, 256), (256, 4), (4, 256), (8, 256)] {
        let dims = BlockDims::new(w, h).unwrap();
        let area = (w * h) as u64;
        assert_eq!(SimdKernels.sse(&a, w, &b, w, dims), square * area);
        assert_eq!(
            u64::from(SimdKernels.sad(&a, w, &b, w, dims)),
            u64::from(value) * area
        );
        assert_eq!(
            SimdKernels.satd(&a, w, &b, w, dims),
            u64::from(value) * area
        );
    }
}

#[test]
fn accumulators_hold_the_largest_differences() {
    check_largest_difference::<u8>(255);
    check_largest_difference::<u16>(1023);
}
