// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use proptest::prelude::*;
use splot_recon::ReconSample;

use super::{fast_bilinear_predict, fast_bilinear_sad, half_sample_sads, rounded_average};
use crate::kernels::{BlockDims, samples};

/// The sum of the four samples around a position, weighted by their distance
/// in eighths; a sample of weight zero is not read.
fn predict_scalar<T: ReconSample>(
    (pred, stride): (&[T], usize),
    (width, height): (usize, usize),
    (xf, yf): (u32, u32),
) -> Vec<u16> {
    let sample = |x: usize, y: usize| {
        let term = |at: usize, weight| match weight {
            0 => 0,
            _ => u32::from(pred[y * stride + x + at].to_u16()) * weight,
        };
        let above = term(0, (8 - xf) * (8 - yf)) + term(1, xf * (8 - yf));
        let below = term(stride, (8 - xf) * yf) + term(stride + 1, xf * yf);
        ((above + below + 32) / 64) as u16
    };
    let rows = (0..height).flat_map(|y| (0..width).map(move |x| (x, y)));
    rows.map(|(x, y)| sample(x, y)).collect()
}

/// [`fast_bilinear_sad`] against [`predict_scalar`].
pub(in crate::kernels) fn sad_scalar<T: ReconSample>(
    (src, stride): (&[T], usize),
    pred: (&[T], usize),
    (width, height): (usize, usize),
    frac: (u32, u32),
    step: usize,
) -> u64 {
    let expected = predict_scalar(pred, (width, (height - 1) * step + 1), frac);
    let rows = src.chunks(stride).zip(expected.chunks(width)).step_by(step);
    let pairs = rows.flat_map(|(a, b)| a[..width].iter().zip(b));
    let sad: u64 = pairs.map(|(a, b)| u64::from(a.to_u16().abs_diff(*b))).sum();
    sad * step as u64
}

/// Checks the prediction, and the SAD of every row and of every second row,
/// on slices that end with the last sample a kernel may read.
fn check<T: ReconSample>(
    (src, sa): (&[T], usize),
    (pred, sb): (&[T], usize),
    (w, h): (usize, usize),
    (xf, yf): (u32, u32),
) {
    let case = format!("{w}x{h}, strides {sa} and {sb}, phase ({xf}, {yf})");
    let dims = BlockDims::new(w, h).unwrap();
    for step in [1, 2] {
        let last = (h - 1) * step;
        let src = &src[..last * sa + w];
        let pred = &pred[..(last + usize::from(yf != 0)) * sb + w + usize::from(xf != 0)];
        if w <= 64 {
            let sad = sad_scalar((src, sa), (pred, sb), (w, h), (xf, yf), step);
            let got = fast_bilinear_sad(
                crate::simd_backend(),
                (src, sa),
                (pred, sb),
                dims,
                (xf, yf),
                step,
            );
            assert_eq!(got, sad, "SAD of every {step}. row, {case}");
        }
        if step == 1 {
            let mut out: Vec<T> = samples(w * h, 1);
            fast_bilinear_predict(crate::simd_backend(), pred, sb, &mut out, dims, (xf, yf));
            let expected = predict_scalar((pred, sb), (w, h), (xf, yf));
            assert!(out.iter().map(|x| x.to_u16()).eq(expected), "{case}");
        }
    }
}

/// Checks both half-sample SADs on each axis, on slices that end with the last
/// sample a kernel may read.
fn check_halves<T: ReconSample>(
    (src, sa): (&[T], usize),
    (pred, sb): (&[T], usize),
    (w, h): (usize, usize),
) {
    let dims = BlockDims::new(w, h).unwrap();
    for (step, vertical) in [(1, false), (1, true), (2, false), (2, true)] {
        let last = (h - 1) * step;
        let (beside, frac) = if vertical { (sb, (0, 4)) } else { (1, (4, 0)) };
        let src = &src[..last * sa + w];
        let pred = &pred[..last * sb + w + 2 * beside];
        let expected = [0, beside]
            .map(|start| sad_scalar((src, sa), (&pred[start..], sb), (w, h), frac, step));
        let got = half_sample_sads(
            crate::simd_backend(),
            (src, sa),
            (pred, sb),
            dims,
            beside,
            step,
        );
        assert_eq!(
            got, expected,
            "{w}x{h}, strides {sa} and {sb}, step {step}, {frac:?}"
        );
    }
}

fn check_random<T: ReconSample>(
    (w, h): (usize, usize),
    (sa, sb): (usize, usize),
    frac: (u32, u32),
    seed: u32,
) {
    let len = |stride: usize| 2 * h * stride + w;
    let (src, pred) = (samples::<T>(len(sa), seed), samples::<T>(len(sb), !seed));
    check((&src, sa), (&pred, sb), (w, h), frac);
    if w <= 64 {
        check_halves((&src, sa), (&pred, sb), (w, h));
    }
}

fn check_average<T: ReconSample>((w, h): (usize, usize), seed: u32) {
    let [a, b, mut out] = [seed, !seed, 1].map(|seed| samples::<T>(w * h, seed));
    rounded_average(
        crate::simd_backend(),
        &a,
        &b,
        &mut out,
        BlockDims::new(w, h).unwrap(),
    );
    let expected = a
        .iter()
        .zip(&b)
        .map(|(a, b)| (a.to_u16() + b.to_u16()).div_ceil(2));
    assert!(
        out.iter().map(|x| x.to_u16()).eq(expected),
        "{w}x{h}, seed {seed}"
    );
}

proptest! {
    #[test]
    fn kernels_match_scalar(
        size in (2u32..=8, 2u32..=8).prop_map(|(w, h)| (1usize << w, 1usize << h)),
        pads in (0usize..70, 1usize..70), seed in any::<u32>(),
        phase in prop_oneof![1u32..64, proptest::sample::select(vec![4u32, 32, 36])],
    ) {
        let (strides, frac) = ((size.0 + pads.0, size.0 + pads.1), (phase % 8, phase / 8));
        check_random::<u8>(size, strides, frac, seed);
        check_random::<u16>(size, strides, frac, seed);
        check_average::<u8>(size, seed);
        check_average::<u16>(size, seed);
    }
}

fn check_extremes<T: ReconSample>(max: u16) {
    let patterns: [fn(usize, usize) -> bool; 4] = [
        |_, _| true,
        |x, _| x % 2 == 0,
        |_, y| y % 2 == 0,
        |x, y| (x + y) % 2 == 0,
    ];
    for (w, h) in [(4, 4), (8, 4), (16, 4), (32, 4), (64, 4)] {
        let stride = w + 1;
        for high in patterns {
            let sample = |on: bool| T::try_from_u16(if on { max } else { 0 }).unwrap();
            let pred: Vec<T> = (0..2 * h * stride + w)
                .map(|i| sample(high(i % stride, i / stride)))
                .collect();
            for src in [false, true].map(sample) {
                let src = vec![src; 2 * h * stride];
                check_halves((&src, stride), (&pred, stride), (w, h));
                for phase in 1..64 {
                    let frac = (phase % 8, phase / 8);
                    check((&src, stride), (&pred, stride), (w, h), frac);
                }
            }
        }
    }
}

#[test]
fn every_phase_is_exact_at_the_sample_limits() {
    check_extremes::<u8>(255);
    check_extremes::<u16>(1023);
    check(
        (&vec![0u16; 128 * 64], 64),
        (&vec![1023; 128 * 65], 65),
        (64, 64),
        (4, 4),
    );
}
