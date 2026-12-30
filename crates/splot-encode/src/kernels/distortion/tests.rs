// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_recon::{PlaneSlice, ReconSample};

use crate::kernels::{samples, tail_lengths};
use proptest::prelude::*;

use super::super::{BlockDims, EncoderKernels, ScalarKernels, SimdKernels};

#[test]
fn copy_moments_include_only_the_visible_differences() {
    fn check<T: ReconSample>() {
        for (w, h) in [(4, 4), (8, 16), (19, 7), (64, 32), (128, 256), (256, 256)] {
            let stride = w + 3;
            let len = (h - 1) * stride + w;
            let a = samples::<T>(len, 87);
            let b = samples::<T>(len, 15);
            let (mut sum, mut sq) = (0, 0);
            for (a, b) in a.chunks(stride).zip(b.chunks(stride)) {
                for (a, b) in a.iter().zip(b).take(w) {
                    let d = i64::from(a.to_u16()) - i64::from(b.to_u16());
                    sum += d;
                    sq += (d * d) as u64;
                }
            }
            assert_eq!(
                super::copy_moments(crate::simd_backend(), &a, &b, stride, (w, h)),
                (sum, sq)
            );
        }
    }
    check::<u8>();
    check::<u16>();
}

fn side() -> impl Strategy<Value = usize> {
    (2u32..=8).prop_map(|log2| 1usize << log2)
}

/// The SAD, SSE, SATD and residual of a block.
fn costs<T: ReconSample>(
    kernels: &impl EncoderKernels,
    (a, sa): (&[T], usize),
    (b, sb): (&[T], usize),
    dims: BlockDims,
) -> (u32, u64, u64, Vec<i32>) {
    let mut residual = vec![i32::MAX; dims.width() * dims.height()];
    kernels.residual(crate::simd_backend(), (a, sa), (b, sb), dims, &mut residual);
    (
        kernels.sad(a, sa, b, sb, dims),
        kernels.sse(crate::simd_backend(), (a, sa), (b, sb), dims),
        kernels.satd(a, sa, b, sb, dims),
        residual,
    )
}

fn check_block<T: ReconSample>((w, h): (usize, usize), (sa, sb): (usize, usize), seed: u32) {
    let dims = BlockDims::new(w, h).unwrap();
    let a: Vec<T> = samples((h - 1) * sa + w, seed);
    let b: Vec<T> = samples((h - 1) * sb + w, !seed);
    let (a, b) = ((&a[..], sa), (&b[..], sb));
    assert!(
        costs(&SimdKernels, a, b, dims) == costs(&ScalarKernels, a, b, dims),
        "{w}x{h}, strides {sa} and {sb}, seed {seed}"
    );
    if w >= 8 && h >= 8 {
        let (dims, zeros) = (BlockDims::SQUARE_8, [T::default(); 64]);
        let sad = ScalarKernels.sad(a.0, sa, &zeros, 8, dims);
        let sse = ScalarKernels.sse(None, (a.0, sa), (&zeros, 8), dims);
        assert_eq!(
            crate::kernels::encode_simd!(simd => super::moments8x8(simd, a.0, sa)),
            (u64::from(sad), sse)
        );
        let satd = ScalarKernels.satd(a.0, sa, b.0, sb, dims);
        assert_eq!(super::satd_with(crate::simd_backend(), a, b, dims), satd);
    }
}

fn check_sad_row<T: ReconSample>(
    (w, h): (usize, usize),
    (sa, sb): (usize, usize),
    (count, spare): (usize, usize),
    seed: u32,
) {
    let dims = BlockDims::new(w, h).unwrap();
    let (src_offset, pred_offset) = (seed as usize & 7, !seed as usize & 7);
    let a = &samples::<T>(src_offset + (h - 1) * sa + w, seed)[src_offset..];
    let b = &samples::<T>(
        pred_offset + (h - 1) * sb + w + count.saturating_sub(1) + spare,
        !seed,
    )[pred_offset..];
    let (mut simd, mut scalar) = (vec![u32::MAX; count + 2], vec![1; count]);
    SimdKernels.sad_row(a, sa, b, sb, dims, &mut simd[1..][..count]);
    ScalarKernels.sad_row(a, sa, b, sb, dims, &mut scalar);
    assert_eq!((simd[0], simd[count + 1]), (u32::MAX, u32::MAX));
    assert_eq!(
        simd[1..][..count],
        scalar,
        "{w}x{h}, strides {sa} and {sb}, seed {seed}"
    );
}

/// SAD and SATD of the DC, vertical and horizontal prediction of a block.
fn check_intra_costs<T: ReconSample>(
    (src, stride): (&[T], usize),
    (above, left, dc): (&[T], &[T], u16),
    costs: impl Fn(bool) -> [u32; 3],
) {
    let (w, h) = (above.len(), left.len());
    let dims = BlockDims::new(w, h).unwrap();
    let (sad, satd) = (costs(true), costs(false));
    for mode in 0..3 {
        let dc = T::try_from_u16(dc).unwrap();
        let sample = |i: usize| [dc, above[i % w], left[i / w]][mode];
        let pred: Vec<_> = (0..w * h).map(sample).collect();
        assert_eq!(sad[mode], ScalarKernels.sad(src, stride, &pred, w, dims));
        let expected = ScalarKernels.satd(src, stride, &pred, w, dims);
        assert_eq!(u64::from(satd[mode]), expected, "{w}x{h}, mode {mode}");
    }
}

fn check_general_intra_costs<T: ReconSample>((w, h): (usize, usize), stride: usize, seed: u32) {
    let src: Vec<T> = samples((h - 1) * stride + w, seed);
    let (above, left): (Vec<T>, Vec<T>) = (samples(w, !seed), samples(h, seed >> 1));
    let (src, dc) = ((&src[..], stride), src[seed as usize % w].to_u16());
    check_intra_costs(src, (&above, &left, dc), |sad| {
        super::intra_costs(crate::test_simd_backend(), src, &above, &left, dc, sad)
    });
}

proptest! {
    #[test]
    fn intra_costs_match_scalar(
        stride in 16usize..=128, seed in any::<u32>(), (above, left) in any::<([u8; 8], [u8; 8])>(),
    ) {
        let src = samples(7 * stride + 8, seed);
        let dc = (above.iter().chain(&left).map(|&x| u16::from(x)).sum::<u16>() + 8) / 16;
        check_intra_costs((&src, stride), (&above, &left, dc), |sad| if sad {
            super::intra_costs(crate::test_simd_backend(), (&src, stride), &above, &left, dc, true)
        } else {
            crate::kernels::encode_simd!(simd => super::intra_costs8x8(simd, (&src, stride), above, left))
        });
        for size in [(4, 4), (4, 16), (16, 4), (16, 8), (16, 16)] {
            check_general_intra_costs::<u8>(size, stride, seed);
            check_general_intra_costs::<u16>(size, stride, seed);
        }
    }

    #[test]
    fn block_kernels_match_scalar(
        size in (side(), side()), pads in (0usize..70, 0usize..70), seed in any::<u32>(),
        count in 0usize..20, spare in 0usize..10,
    ) {
        let strides = |width| (width + pads.0, width + pads.1);
        check_block::<u8>(size, strides(size.0), seed);
        check_block::<u16>(size, strides(size.0), seed);
        let narrow = (4 << (seed % 2), size.1);
        check_sad_row::<u8>(narrow, strides(narrow.0), (count, spare), seed);
        check_sad_row::<u16>(narrow, strides(narrow.0), (count, spare), seed);
    }
}

#[test]
fn wide_strided_blocks_match_scalar() {
    for (w, h) in [(32, 8), (32, 32), (64, 16)] {
        check_block::<u16>((w, h), (w + 5, w + 5), 0x1234_9999);
    }
}

/// The costs of two constant blocks.
fn check_flat_costs<T: ReconSample>(
    kernels: &impl EncoderKernels,
    (w, h): (usize, usize),
    [a, b]: [u16; 2],
) {
    let dims = BlockDims::new(w, h).unwrap();
    let (area, diff) = ((w * h) as u64, u64::from(a.abs_diff(b)));
    let [src, pred] = [a, b].map(|value| vec![T::try_from_u16(value).unwrap(); w * h]);
    let (sad, sse, satd, residual) = costs(kernels, (&src, w), (&pred, w), dims);
    assert!(
        residual.iter().all(|&x| x == i32::from(a) - i32::from(b)),
        "{w}x{h}"
    );
    let expected = (diff * area, diff * diff * area, diff * area);
    assert_eq!((u64::from(sad), sse, satd), expected, "{w}x{h}");
}

#[test]
fn constant_difference_values() {
    let byte = crate::kernels::encode_simd!(simd => super::intra_costs8x8(simd, (&[255; 64], 8), [0; 8], [0; 8]));
    assert_eq!(byte, [64 * 255; 3]);
    for (n, fast) in [(8, false), (8, true), (64, true)] {
        let intra = super::intra_costs(
            crate::test_simd_backend(),
            (&[1023u16; 64 * 64][..n * n], n),
            &[0; 64][..n],
            &[0; 64][..n],
            0,
            fast,
        );
        assert_eq!(intra, [(n * n) as u32 * 1023; 3]);
    }
    for size in [(4, 4), (8, 8), (16, 4), (128, 128), (256, 256)] {
        check_flat_costs::<u16>(&ScalarKernels, size, [300, 297]);
        check_flat_costs::<u16>(&SimdKernels, size, [300, 297]);
    }
}

#[test]
fn satd_of_one_hadamard_basis_is_one_coefficient() {
    for (w, h) in [(4, 4), (8, 8), (8, 16), (16, 8), (16, 16)] {
        let dims = BlockDims::new(w, h).unwrap();
        let a = [110u8, 90].repeat(w * h / 2);
        let b = vec![100u8; w * h];
        assert_eq!(ScalarKernels.satd(&a, w, &b, w, dims), 10 * (w * h) as u64);
        assert_eq!(SimdKernels.satd(&a, w, &b, w, dims), 10 * (w * h) as u64);
    }
}

/// One sample reaches every coefficient of its tile, so the SATD gives the size
/// of the tile.
#[test]
fn satd_tiles_are_8x8_where_both_sides_allow_it() {
    for (w, h, tile) in [(4, 4, 16), (4, 8, 16), (16, 4, 16), (8, 8, 64), (32, 8, 64)] {
        let dims = BlockDims::new(w, h).unwrap();
        let (mut a, b) = (vec![100u8; w * h], vec![100u8; w * h]);
        a[w * h - 2] += 5;
        assert_eq!(ScalarKernels.satd(&a, w, &b, w, dims), 5 * tile, "{w}x{h}");
        assert_eq!(SimdKernels.satd(&a, w, &b, w, dims), 5 * tile, "{w}x{h}");
    }
}

#[test]
fn rejects_unsupported_sizes() {
    assert!(BlockDims::new(2, 4).is_err());
    assert!(BlockDims::new(12, 4).is_err());
    assert!(BlockDims::new(4, 512).is_err());
}

/// Rows of two lengths, and the absolute differences of the shorter one.
fn check_rows<T: ReconSample>() {
    for len in tail_lengths(16) {
        let (a, b): (Vec<T>, Vec<T>) = (samples(len, 1), samples(len + 3, 2));
        let sse = ScalarKernels.sse_row(&a, &b);
        assert_eq!(SimdKernels.sse_row(&a, &b), sse, "{len}");
        assert_eq!(SimdKernels.sse_row(&b, &a), sse, "{len}");
        let rows = [(&a[..], &b[..]), (&b[..], &a[..]), (&a[..0], &b[..])];
        assert_eq!(
            super::sse_rows(crate::simd_backend(), rows.into_iter()),
            2 * sse
        );
        let pairs = a.iter().zip(&b);
        let diffs: Vec<_> = pairs
            .map(|(a, b)| a.to_u16().abs_diff(b.to_u16()))
            .collect();
        let sum = diffs.iter().copied().map(u32::from).sum();
        let max = diffs.into_iter().max().unwrap_or(0);
        assert_eq!(
            crate::kernels::encode_simd!(simd => super::abs_diff_row(simd, &a, &b[..len])),
            (sum, max),
            "{len}"
        );
        let b = &b[..len];
        let total = |v: &[T]| v.iter().map(|x| u64::from(x.to_u16())).sum::<u64>();
        let gain = ((total(&a) << 12) / total(b).max(1)).min(65536) as u32;
        let rows = [(a.as_slice(), b)].into_iter();
        for g in [0, 2048, 4096, 4097, 65536, gain] {
            let mut out = vec![T::try_from_u16(165).unwrap(); len + 2];
            super::scale_samples(crate::test_simd_backend(), b, &mut out[1..=len], g);
            let scaled = b.iter().map(|x| {
                let v = (u32::from(x.to_u16()) * g + 2048) >> 12;
                (v as u16).min(T::MAX_VALUE.min(1023))
            });
            assert!(out[1..=len].iter().map(|x| x.to_u16()).eq(scaled.clone()));
            assert_eq!([out[0], out[len + 1]].map(T::to_u16), [165; 2]);
            let sad = a
                .iter()
                .zip(scaled)
                .map(|(x, y)| u64::from(x.to_u16().abs_diff(y)))
                .sum::<u64>();
            assert_eq!(
                super::scaled_sad(crate::simd_backend(), rows.clone(), g),
                sad
            );
            if g == gain {
                assert_eq!(
                    super::match_gain(crate::test_simd_backend(), rows.clone()),
                    (10 * sad < 9 * u64::from(sum)).then_some(gain)
                );
            }
        }
    }
}

#[test]
fn row_kernels_match_scalar_at_every_tail_length() {
    check_rows::<u8>();
    check_rows::<u16>();
    let rows = [(&[18u8, 43][..], &[10u8, 20][..]), (&[59][..], &[30][..])].into_iter();
    assert_eq!(
        super::match_gain(crate::test_simd_backend(), rows.clone()),
        Some(2 << 12)
    );
    assert_eq!(super::scaled_sad(crate::simd_backend(), rows, 2 << 12), 6);
}

/// The SSE after a residual, for whole blocks and for each visible part of
/// them, with residuals past every limit of the sum.
fn check_residual_sse<T: ReconSample>(max: u16) {
    let mut rng = crate::test_support::Rng::new(u64::from(max));
    let extremes = [
        i32::MIN,
        -70_000,
        -32_768,
        -1023,
        1023,
        32_767,
        70_000,
        i32::MAX,
    ];
    for (w, h) in [
        (4, 4),
        (4, 16),
        (8, 4),
        (8, 32),
        (16, 8),
        (32, 16),
        (64, 64),
    ] {
        let dims = BlockDims::new(w, h).unwrap();
        let (sa, sb) = (w + 5, w + 3);
        let source: Vec<T> = samples((h - 1) * sa + w, 3);
        let pred: Vec<T> = samples((h - 1) * sb + w, 4);
        let residual: Vec<i32> = (0..w * h)
            .map(|_| match rng.below(4) {
                0 => extremes[rng.below(8) as usize],
                _ => rng.below(1401) as i32 - 700,
            })
            .collect();
        let sizes = [(w, h), (w - 1, h), (w, h - 1), (1, 1), (w / 2 + 1, h / 2)];
        for visible in sizes.into_iter().chain((1..=w).map(|w| (w, 1))) {
            let cost = |kernels: &dyn Fn(_, _) -> u64| kernels((&source[..], sa), (&pred[..], sb));
            assert_eq!(
                cost(&|a, b| SimdKernels.residual_sse(
                    crate::simd_backend(),
                    a,
                    b,
                    &residual,
                    (dims, visible),
                    max
                )),
                cost(&|a, b| ScalarKernels.residual_sse(
                    None,
                    a,
                    b,
                    &residual,
                    (dims, visible),
                    max
                )),
                "{w}x{h}, visible {visible:?}, max {max}"
            );
        }
    }
}

#[test]
fn residual_sse_matches_scalar_for_every_visible_part() {
    check_residual_sse::<u8>(255);
    check_residual_sse::<u16>(255);
    check_residual_sse::<u16>(1023);
}

/// The largest difference of a sample type at the accumulator limits.
fn check_largest_difference<T: ReconSample>(value: u16) {
    let n = 65_537;
    let (a, b) = (
        vec![T::default(); n],
        vec![T::try_from_u16(value).unwrap(); n],
    );
    let square = u64::from(value).pow(2);
    assert_eq!(
        crate::kernels::encode_simd!(simd => super::moments8x8(simd, &b, 8)),
        (u64::from(value) * 64, square * 64)
    );
    for len in [16, 17, 32_767, 32_768, 32_769, n] {
        assert_eq!(SimdKernels.sse_row(&a[..len], &b), square * len as u64);
        let sum = u32::from(value) * len as u32;
        assert_eq!(
            crate::kernels::encode_simd!(simd => super::abs_diff_row(simd, &a[..len], &b[..len])),
            (sum, value)
        );
    }
    for size in [(256, 256), (128, 256), (256, 4), (4, 256), (8, 256)] {
        check_flat_costs::<T>(&SimdKernels, size, [0, value]);
    }
}

#[test]
fn accumulators_hold_the_largest_differences() {
    check_largest_difference::<u8>(255);
    check_largest_difference::<u16>(1023);
}

#[test]
fn sad_extremes_match_the_oracle() {
    fn check<T: ReconSample + PartialEq>(max: u16) {
        let high = T::try_from_u16(max).unwrap();
        for (w, h) in [
            (8, 8),
            (16, 4),
            (16, 16),
            (32, 8),
            (32, 32),
            (64, 16),
            (256, 256),
        ] {
            let dims = BlockDims::new(w, h).unwrap();
            let stride = w + 5;
            let a: Vec<_> = (0..stride * h)
                .map(|i| if i % 2 == 0 { high } else { T::default() })
                .collect();
            let b: Vec<_> = a
                .iter()
                .map(|&v| if v == high { T::default() } else { high })
                .collect();
            let expected = ScalarKernels.sad(&a, stride, &b, stride, dims);
            assert_eq!(expected, u32::from(max) * (w * h) as u32);
            assert_eq!(SimdKernels.sad(&a, stride, &b, stride, dims), expected);
        }
    }
    check::<u8>(255);
    check::<u16>(1023);
}

#[test]
fn sad_row_matches_scalar_at_lane_and_accumulator_boundaries() {
    fn check_all<T: ReconSample>(max: u16) {
        let hi = T::try_from_u16(max).unwrap();
        let lo = T::default();
        for (w, h) in [
            (4, 4),
            (4, 8),
            (4, 16),
            (4, 32),
            (4, 64),
            (4, 256),
            (8, 4),
            (8, 8),
            (8, 16),
            (8, 32),
            (8, 64),
            (8, 256),
            (16, 4),
            (16, 8),
            (16, 16),
            (16, 32),
            (16, 64),
            (32, 4),
            (32, 8),
            (32, 16),
            (64, 4),
            (64, 8),
            (128, 4),
        ] {
            let dims = BlockDims::new(w, h).unwrap();
            for count in [
                0, 1, 4, 5, 7, 8, 9, 12, 13, 15, 16, 17, 31, 32, 33, 47, 48, 49, 65,
            ] {
                check_sad_row::<T>((w, h), (w + 3, w + count + 1), (count, 0), count as u32 + 9);
            }
            let (sa, sb, count) = (w, w + 64, 65);
            let src = vec![lo; (h - 1) * sa + w];
            let pred: Vec<T> = (0..(h - 1) * sb + w + count - 1)
                .map(|i| if i & 1 == 0 { hi } else { lo })
                .collect();
            let (mut simd, mut scalar) = (vec![0; count], vec![1; count]);
            SimdKernels.sad_row(&src, sa, &pred, sb, dims, &mut simd);
            ScalarKernels.sad_row(&src, sa, &pred, sb, dims, &mut scalar);
            assert_eq!(simd, scalar, "extremes {w}x{h} {}", T::TYPE_NAME);
        }
    }
    check_all::<u8>(255);
    check_all::<u16>(1023);
    for count in 3..=5 {
        for spare in 0..=2 {
            check_sad_row::<u8>((4, 4), (7, 11), (count, spare), 73);
        }
    }
}

#[test]
fn source_lines_and_palette_rows_match_visible_samples() {
    fn check<T: ReconSample>(max: u16) {
        let mut values = Vec::new();
        for (w, h) in [
            (4, 4),
            (7, 9),
            (8, 16),
            (16, 8),
            (17, 15),
            (32, 16),
            (64, 64),
        ] {
            let stride = w + 3;
            let block: Vec<_> = (0..h * stride)
                .map(|i| T::try_from_u16(if i % 11 == 0 { 0 } else { max }).unwrap())
                .collect();
            let mut rows = vec![0u64; h];
            let mut cols = vec![0u64; w];
            let mut expected = Vec::new();
            for (row, group) in rows.iter_mut().zip(block.chunks(stride)) {
                for (col, &s) in cols.iter_mut().zip(group) {
                    let v = s.to_u16();
                    expected.push(v);
                    *row += u64::from(v);
                    *col += u64::from(v);
                }
            }
            let spread = [rows, cols].map(|sums| {
                sums.len() as u64 * sums.iter().map(|s| s * s).sum::<u64>()
                    - sums.iter().sum::<u64>().pow(2)
            });
            assert_eq!(
                super::line_variances(crate::test_simd_backend(), &block, stride, (w, h)),
                spread
            );
            super::luma_values(
                crate::test_simd_backend(),
                &block,
                stride,
                (w, h),
                &mut values,
            );
            assert_eq!(values, expected);
        }
    }
    check::<u8>(255);
    check::<u16>(1023);
}

#[test]
fn left_border_ends_on_the_last_available_sample() {
    let plane: Vec<u16> = (0..4096).map(|i| i % 1024).collect();
    for n in 4..=129 {
        let samples = &plane[..=(n - 1) * 21];
        let mut column = vec![0; n];
        super::read_column(samples, 21, &mut column);
        assert!(
            column
                .iter()
                .copied()
                .eq(samples.iter().step_by(21).copied())
        );
    }
}

#[test]
fn sse_blocks_match_scalar() {
    fn check<T: ReconSample>(max: usize, (width, height): (usize, usize), block: (usize, usize)) {
        let plane = |seed: usize| -> Vec<T> {
            let value = |i: usize| match seed {
                0 => max * usize::from(i % 7 != 3),
                _ => i.wrapping_mul(i) % 5 * (max / 200),
            };
            (0..width * height)
                .map(|i| T::try_from_u16(value(i) as u16).unwrap())
                .collect()
        };
        let planes = [0, 1].map(plane);
        let mut expected = vec![0; width.div_ceil(block.0) * height.div_ceil(block.1)];
        for (y, (a, b)) in planes[0]
            .chunks(width)
            .zip(planes[1].chunks(width))
            .enumerate()
        {
            for (x, (a, b)) in a.chunks(block.0).zip(b.chunks(block.0)).enumerate() {
                expected[y / block.1 * width.div_ceil(block.0) + x] += super::sse_row_scalar(a, b);
            }
        }
        let [a, b] = planes
            .each_ref()
            .map(|samples| PlaneSlice::from_contiguous(samples, width, height).unwrap());
        let found = super::sse_blocks(Some(crate::test_simd_backend()), a, b, block);
        assert_eq!(found, expected, "{width}x{height} {block:?}");
    }
    for (size, block) in [
        ((1, 3), (3, 3)),
        ((15, 9), (4, 4)),
        ((97, 50), (22, 24)),
        ((64, 33), (44, 12)),
        ((3, 9000), (9000, 9000)),
    ] {
        check::<u8>(255, size, block);
        check::<u16>(1023, size, block);
    }
}
