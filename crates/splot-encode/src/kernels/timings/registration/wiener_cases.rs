// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_recon::ReconSample;

use super::super::{bytes, samples, wiener};
use super::*;
use wiener::{CELL, CellRow, ChromaAccumulator, LumaAccumulator, WienerStats};

pub(super) fn register(depth: BitDepth) {
    let planes = [19, 27].map(|seed| samples(STRIDE * STRIDE, depth, seed));
    let luma = samples(STRIDE * STRIDE, depth, 31);
    match depth {
        BitDepth::Eight => blocks(depth, &planes.each_ref().map(|plane| bytes(plane)), &luma),
        BitDepth::Ten => blocks(depth, &planes, &luma),
    }
}

const STRIDE: usize = 72;

/// The row of cells `y` of a block `width` samples wide.
fn cells<const SIDE: usize, T>(
    planes: &[Vec<T>; 2],
    y: usize,
    width: usize,
) -> CellRow<'_, T, SIDE> {
    CellRow {
        window: rows(&planes[0], y),
        source: rows(&planes[1], y),
        visible: (width, CELL),
    }
}

fn rows<const N: usize, T>(plane: &[T], y: usize) -> [&[T]; N] {
    core::array::from_fn(|i| &plane[(CELL * y + i) * STRIDE..][..STRIDE])
}

fn blocks<T: ReconSample>(depth: BitDepth, planes: &[Vec<T>; 2], chroma_luma: &[u16]) {
    let backend = crate::simd_backend();
    let one = [0; 256];
    let clustered: [u8; 256] = std::array::from_fn(|i| (i / 16 * 64 + i % 16 * 16) as u8);
    let dispersed: [u8; 256] = std::array::from_fn(|i| (i * 149 + 13) as u8);
    for (name, width, classes) in [
        ("wiener_luma", 64, &one),
        ("wiener_class/clustered", 64, &clustered),
        ("wiener_class/dispersed", 64, &dispersed),
        ("wiener_class/dispersed/partial-cell", 63, &dispersed),
    ] {
        let count = usize::from(*classes.iter().max().unwrap()) + 1;
        let lines = classes.as_chunks::<16>().0;
        equations(
            depth,
            (name, 16, (width, 64)),
            (planes, classes),
            || (0..count).map(|_| LumaAccumulator::new(backend)).collect(),
            |accumulators: &mut Vec<_>| {
                for (y, classes) in lines.iter().enumerate() {
                    wiener::add_luma(&cells(black_box(planes), y, width), classes, accumulators);
                }
                accumulators.iter_mut().map(LumaAccumulator::take).collect()
            },
            || {
                let mut expected = vec![WienerStats::new(16); count];
                for (y, classes) in lines.iter().enumerate() {
                    wiener::add_luma_scalar(&cells(planes, y, width), classes, &mut expected);
                }
                expected
            },
        );
    }
    for (name, width, height) in [
        ("wiener_chroma", 32, 32),
        ("wiener_chroma/4", 4, 32),
        ("wiener_chroma/7", 7, 32),
    ] {
        let luma = |y| rows(black_box(chroma_luma), y);
        equations(
            depth,
            (name, 18, (width, height)),
            (planes, &[]),
            || ChromaAccumulator::new(backend),
            |accumulator| {
                for y in 0..height / CELL {
                    wiener::add_chroma(&cells(black_box(planes), y, width), luma(y), accumulator);
                }
                vec![accumulator.take()]
            },
            || {
                let mut expected = WienerStats::new(18);
                for y in 0..height / CELL {
                    wiener::add_chroma_scalar(&cells(planes, y, width), luma(y), &mut expected);
                }
                vec![expected]
            },
        );
    }
}

fn equations<T: ReconSample, A>(
    depth: BitDepth,
    (name, coefficients, (width, height)): (&str, usize, (usize, usize)),
    (planes, classes): (&[Vec<T>; 2], &[u8]),
    initial: impl Fn() -> A,
    run: impl Fn(&mut A) -> Vec<WienerStats>,
    scalar: impl Fn() -> Vec<WienerStats>,
) {
    let case = Workload::new(
        depth,
        name,
        "wiener-normal-equations",
        format_args!(
            r#""coefficients":{coefficients},"width":{width},"height":{height},"stride":{STRIDE},"sample_bytes":{},"includes_flush":true,"pixels_per_call":{}"#,
            size_of::<T>(),
            width * height
        ),
        || {
            let samples = planes
                .iter()
                .flatten()
                .flat_map(|x| x.to_u16().to_le_bytes());
            fingerprint(samples.chain(classes.iter().copied()))
        },
    );
    case.checked(
        "",
        "encoder-wiener-normal-equations",
        initial,
        run,
        |label, _, stats| assert_eq!(stats, scalar(), "{label}, normal equations"),
    );
}
