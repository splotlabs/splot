// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{sse_row_scalar, sse_row_simd};
use crate::kernels::{tail_lengths, test_samples};
use proptest::prelude::*;

use super::super::{BlockDims, EncoderKernels, ScalarKernels, SimdKernels, kernels};

fn side() -> impl Strategy<Value = usize> {
    (2u32..=8).prop_map(|log2| 1usize << log2)
}

/// Two strided blocks of `w x h` samples below `2^bits`.
fn blocks() -> impl Strategy<Value = (BlockDims, usize, Vec<u16>, usize, Vec<u16>)> {
    (
        side(),
        side(),
        prop_oneof![0usize..9, 9usize..300],
        prop_oneof![0usize..9, 9usize..300],
        prop_oneof![Just(8u32), Just(10), Just(16)],
    )
        .prop_flat_map(|(w, h, pad_a, pad_b, bits)| {
            let max = ((1u32 << bits) - 1) as u16;
            let (sa, sb) = (w + pad_a, w + pad_b);
            (
                Just(BlockDims::new(w, h).unwrap()),
                Just(sa),
                proptest::collection::vec(0..=max, (h - 1) * sa + w),
                Just(sb),
                proptest::collection::vec(0..=max, (h - 1) * sb + w),
            )
        })
}

proptest! {
    #[test]
    fn lookahead_costs_match_scalar(
        sa in 8usize..=128, sb in 8usize..=128, seed in any::<u32>(),
        (above, left) in any::<([u8; 8], [u8; 8])>(),
    ) {
        let (a, b) = (test_samples(7 * sa + 8, 8, seed), test_samples(7 * sb + 8, 8, !seed));
        let bytes = |v: &[u16]| v.iter().map(|&x| x as u8).collect::<Vec<_>>();
        let src = bytes(&a);
        let satd = super::satd8x8((&src, sa), (&bytes(&b), sb));
        let dims = BlockDims::SQUARE_8;
        prop_assert_eq!(satd, ScalarKernels.satd(&a, sa, &b, sb, dims));

        let sum = above.iter().chain(&left).map(|&x| u16::from(x)).sum::<u16>();
        let dc = (sum + 8) / 16;
        let sad = super::intra_costs8x8((&src, sa), above, left, true);
        let satd = super::intra_costs8x8((&src, sa), above, left, false);
        for mode in 0..3 {
            let pred: [u16; 64] = core::array::from_fn(|i| {
                [dc, u16::from(above[i % 8]), u16::from(left[i / 8])][mode]
            });
            prop_assert_eq!(sad[mode], ScalarKernels.sad(&a, sa, &pred, 8, dims));
            prop_assert_eq!(u64::from(satd[mode]), ScalarKernels.satd(&a, sa, &pred, 8, dims));
        }
    }

    /// SADs at consecutive horizontal candidates, with slices that hold
    /// every candidate or fewer.
    #[test]
    fn row_sad_simd_matches_scalar(
        (dims, sa, a, sb, b) in blocks(),
        extra in 0usize..40,
        count in 0usize..20,
        short in any::<prop::sample::Index>(),
    ) {
        let mut b = b;
        b.extend((0..extra + count).map(|i| (i * 37 % 1021) as u16));
        let b = if count % 3 == 0 { &b[..short.index(b.len() + 1)] } else { &b[..] };
        let (mut simd, mut scalar) = (vec![0; count], vec![1; count]);
        SimdKernels.sad_row(&a, sa, b, sb, dims, &mut simd);
        ScalarKernels.sad_row(&a, sa, b, sb, dims, &mut scalar);
        prop_assert_eq!(simd, scalar);
    }

    /// Rows of any length, both slices of different lengths.
    #[test]
    fn row_sse_simd_matches_scalar(
        a in proptest::collection::vec(any::<u16>(), 0..100),
        b in proptest::collection::vec(any::<u16>(), 0..100),
    ) {
        prop_assert_eq!(SimdKernels.sse_row(&a, &b), ScalarKernels.sse_row(&a, &b));
    }

    /// Short sample slices and a short `out` drop the same rows on both paths.
    #[test]
    fn simd_matches_scalar_on_full_and_short_slices(
        (dims, sa, a, sb, b) in blocks(),
        (ka, kb, ko) in any::<(prop::sample::Index, prop::sample::Index, prop::sample::Index)>(),
    ) {
        let n = dims.width() * dims.height();
        for (a, b, len, init) in [
            (&a[..], &b[..], n, (0, 1)),
            (&a[..ka.index(a.len()+1)], &b[..kb.index(b.len()+1)], ko.index(n+1), (7, 7)),
        ] {
            if sa >= 8 {
                let d = BlockDims::SQUARE_8;
                let sum = ScalarKernels.sad(a, sa, &[0; 64], 8, d);
                let squares = ScalarKernels.sse(a, sa, &[0; 64], 8, d);
                prop_assert_eq!(super::moments8x8(a, sa), (u64::from(sum), squares));
            }
            prop_assert_eq!(SimdKernels.sad(a, sa, b, sb, dims), ScalarKernels.sad(a, sa, b, sb, dims));
            prop_assert_eq!(SimdKernels.sse(a, sa, b, sb, dims), ScalarKernels.sse(a, sa, b, sb, dims));
            prop_assert_eq!(SimdKernels.satd(a, sa, b, sb, dims), ScalarKernels.satd(a, sa, b, sb, dims));
            let (mut simd, mut scalar) = (vec![init.0; len], vec![init.1; len]);
            SimdKernels.residual(a, sa, b, sb, dims, &mut simd);
            ScalarKernels.residual(a, sa, b, sb, dims, &mut scalar);
            prop_assert_eq!(simd, scalar);
        }
    }
}

#[test]
fn four_by_four_handles_strides_and_short_rows_at_full_sample_range() {
    let dims = BlockDims::new(4, 4).unwrap();
    let mut src = [98; 31];
    let mut pred = [721; 37];
    for row in 0..4 {
        for x in 0..4 {
            src[row * 9 + x] = if (row + x) % 2 == 0 { u16::MAX } else { 0 };
            pred[row * 11 + x] = u16::MAX - src[row * 9 + x];
        }
    }
    for a in [&src[..], &src[..30]] {
        for b in [&pred[..], &pred[..36]] {
            let (simd, scalar) = (SimdKernels, ScalarKernels);
            assert_eq!(simd.sad(a, 9, b, 11, dims), scalar.sad(a, 9, b, 11, dims));
            assert_eq!(simd.sse(a, 9, b, 11, dims), scalar.sse(a, 9, b, 11, dims));
            for out_len in [0, 3, 4, 12, 15, 16, 21] {
                let (mut simd, mut scalar) = (vec![-77; out_len], vec![-77; out_len]);
                SimdKernels.residual(a, 9, b, 11, dims, &mut simd);
                ScalarKernels.residual(a, 9, b, 11, dims, &mut scalar);
                assert_eq!(simd, scalar, "out_len={out_len}");
            }
        }
    }
}

#[test]
fn residual_matches_scalar_across_widths_and_extremes() {
    for (w, h) in [(4, 4), (4, 8), (8, 4), (8, 8), (16, 4), (32, 8), (64, 4)] {
        let dims = BlockDims::new(w, h).unwrap();
        let (sa, sb) = (w + 3, w + 5);
        let a = test_samples(h * sa, 16, (w * 17 + h) as u32);
        let b = test_samples(h * sb, 16, (w * 31 + h) as u32);
        for out_len in [w * h + 5, w * h, w * (h - 1) + w - 1] {
            let (mut simd, mut scalar) = (vec![123_456; out_len], vec![123_456; out_len]);
            SimdKernels.residual(&a, sa, &b, sb, dims, &mut simd);
            ScalarKernels.residual(&a, sa, &b, sb, dims, &mut scalar);
            assert_eq!(simd, scalar, "{w}x{h} out_len={out_len}");
        }
    }
}

#[test]
fn constant_difference_values() {
    for fast in [false, true] {
        let intra = super::intra_costs8x8((&[255; 64], 8), [0; 8], [0; 8], fast);
        assert_eq!(intra, [64 * 255; 3]);
    }
    for (w, h) in [(4, 4), (8, 8), (16, 4), (128, 128), (256, 256)] {
        let dims = BlockDims::new(w, h).unwrap();
        let a = vec![300u16; w * h];
        let b = vec![297u16; w * h];
        let n = (w * h) as u64;
        let scalar: &dyn EncoderKernels = &ScalarKernels;
        for k in [scalar, &SimdKernels, kernels()] {
            assert_eq!(u64::from(k.sad(&a, w, &b, w, dims)), 3 * n);
            assert_eq!(k.sse(&a, w, &b, w, dims), 9 * n);
            assert_eq!(k.satd(&a, w, &b, w, dims), 3 * n, "flat SATD at {w}x{h}");
        }
    }
}

#[test]
fn satd_of_one_hadamard_basis_is_one_coefficient() {
    for (w, h) in [(4, 4), (8, 8), (8, 16), (16, 8), (16, 16)] {
        let dims = BlockDims::new(w, h).unwrap();
        let a = [110, 90].repeat(w * h / 2);
        let b = vec![100; w * h];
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

#[test]
fn row_sse_matches_scalar_at_every_tail_length() {
    for bits in [8, 10, 16] {
        for len in tail_lengths(16) {
            let (a, b) = (test_samples(len, bits, 1), test_samples(len + 3, bits, 2));
            for (a, b) in [(&a, &b), (&b, &a)] {
                assert_eq!(sse_row_simd(a, b), sse_row_scalar(a, b), "{bits}b/{len}");
            }
        }
    }
}

#[test]
fn accumulator_and_signed_difference_boundaries() {
    let a = vec![0; 65_536];
    for v in [0, 1023, 1024, 32767, 32768, 32769, u16::MAX] {
        let b = vec![v; a.len()];
        let square = u64::from(v).pow(2);
        assert_eq!(super::moments8x8(&b, 8), (u64::from(v) * 64, square * 64));
        for len in [16, 17, 32, 33, 32767, 32768, 32769, 65536] {
            assert_eq!(sse_row_simd(&a[..len], &b), square * len as u64);
        }
        let dims = BlockDims::new(256, 256).unwrap();
        assert_eq!(SimdKernels.sse(&a, 256, &b, 256, dims), square << 16);
        assert_eq!(SimdKernels.sad(&a, 256, &b, 256, dims), u32::from(v) << 16);
        assert_eq!(SimdKernels.satd(&a, 256, &b, 256, dims), u64::from(v) << 16);
    }
}
